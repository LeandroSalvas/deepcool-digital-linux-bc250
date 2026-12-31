//! Transporte USB hidraw resiliente para o DeepCool CH270 (`3633:0016`).
//!
//! Design (confirmado no código-fonte do kernel `drivers/hid/hidraw.c` e `fs/select.c`):
//! - `write()` em hidraw cai em `hidraw_send_report` → `usbhid_output_report` →
//!   `usb_interrupt_msg(..., USB_CTRL_SET_TIMEOUT = 5000 ms)`, que pode bloquear no
//!   kernel mesmo com `O_NONBLOCK`. Por isso a escrita roda SEMPRE numa thread dedicada,
//!   nunca no loop principal, e o shutdown NUNCA faz `join` bloqueante dela.
//! - `poll` no fd hidraw com `events = 0`: o kernel mascara `EPOLLOUT` (`mask & filter` em
//!   `do_pollfd`), mas mantém `EPOLLERR | EPOLLHUP` (`filter = events | EPOLLERR | EPOLLHUP`).
//!   Logo `poll` dorme de verdade no kernel (sem busy-wait) e acorda na hora em unplug/reset/revoke.
//! - Todo `File` hidraw é aberto com `O_WRONLY | O_NONBLOCK | O_CLOEXEC` e fechado via RAII (`Drop`)
//!   em qualquer falha — sem vazamento de FDs nem reuso acidental de número de `hidrawN`.
//! - Logs só em transições de estado/categoria de erro (nunca a cada retry de backoff).

use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};

use crate::protocol::REPORT_LEN;
use crate::sensors::hwmon::is_indexed_name;
use crate::sysutil::{lock_unpoison, sleep_interruptible};

const VID_CH270: u32 = 0x3633;
const PID_CH270: u32 = 0x0016;
const BUS_USB: u32 = 0x0003;

const SYSFS_HIDRAW_ROOT: &str = "/sys/class/hidraw";
const DEV_ROOT: &str = "/dev";

const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const STABLE_RESET: Duration = Duration::from_secs(30);
const IDLE_POLL_CAP: Duration = Duration::from_millis(50);
const MAX_TRANSIENT_ERRORS: u32 = 20;

/// Pacote mais recente produzido pelo loop principal.
/// A seção crítica copia apenas 64 bytes na stack (nunca executa I/O sob o mutex).
pub struct SharedPacket {
    slot: Mutex<[u8; REPORT_LEN]>,
}

impl SharedPacket {
    pub fn new(initial: [u8; REPORT_LEN]) -> Self {
        Self {
            slot: Mutex::new(initial),
        }
    }

    pub fn publish(&self, packet: [u8; REPORT_LEN]) {
        let mut guard = lock_unpoison(&self.slot);
        *guard = packet;
    }

    fn snapshot(&self) -> [u8; REPORT_LEN] {
        *lock_unpoison(&self.slot)
    }
}

/// Verifica se o conteúdo de `uevent` pertence a um dispositivo USB HID (`bus=0003`)
/// com VID `0x3633` e PID `0x0016` (ex.: `HID_ID=0003:00003633:00000016`).
/// Tolerante a zeros à esquerda, CRLF e ordem das linhas; rejeita hex inválido/overflow.
pub fn is_ch270_uevent(content: &str) -> bool {
    for line in content.lines() {
        let trimmed = line.trim();
        let Some(val) = trimmed.strip_prefix("HID_ID=") else {
            continue;
        };
        let mut parts = val.trim().split(':');
        let (Some(bus_s), Some(vid_s), Some(pid_s), None) = (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return false;
        };
        if bus_s.is_empty() || vid_s.is_empty() || pid_s.is_empty() {
            return false;
        }
        if !bus_s.bytes().all(|b| b.is_ascii_hexdigit())
            || !vid_s.bytes().all(|b| b.is_ascii_hexdigit())
            || !pid_s.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return false;
        }
        let bus = u32::from_str_radix(bus_s, 16);
        let vid = u32::from_str_radix(vid_s, 16);
        let pid = u32::from_str_radix(pid_s, 16);
        return matches!((bus, vid, pid), (Ok(BUS_USB), Ok(VID_CH270), Ok(PID_CH270)));
    }
    false
}

fn parse_major_minor(content: &str) -> Option<(u64, u64)> {
    let t = content.trim();
    let (maj_s, min_s) = t.split_once(':')?;
    if maj_s.is_empty()
        || min_s.is_empty()
        || !maj_s.bytes().all(|b| b.is_ascii_digit())
        || !min_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some((maj_s.parse().ok()?, min_s.parse().ok()?))
}

/// Lista candidatos `(caminho_em_/dev, dir_hidraw_no_sysfs)` ordenados pelo número `hidrawN`.
/// Alocação permitida: executa só na thread escritora durante tentativa de conexão.
fn candidate_nodes(sysfs_root: &Path, dev_root: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut found: Vec<(u32, PathBuf, PathBuf)> = Vec::new();
    let Ok(entries) = fs::read_dir(sysfs_root) else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !is_indexed_name(name_str, "hidraw") {
            continue;
        }
        let num = name_str["hidraw".len()..].parse::<u32>().unwrap_or(u32::MAX);
        let sys_dir = entry.path();
        let Ok(uevent) = fs::read_to_string(sys_dir.join("device/uevent")) else {
            continue;
        };
        if is_ch270_uevent(&uevent) {
            found.push((num, sys_dir, dev_root.join(name_str)));
        }
    }
    found.sort_by_key(|(num, _, _)| *num);
    found.into_iter().map(|(_, s, d)| (d, s)).collect()
}

/// Valida que o nó `/dev/hidrawN` existe, é character device e seu `rdev` (major:minor)
/// bate com `<sysfs>/dev` — protege contra condição de corrida de reaproveitamento de `hidrawN`.
fn node_matches_sysdev(node: &Path, sys_dir: &Path) -> bool {
    let Ok(dev_str) = fs::read_to_string(sys_dir.join("dev")) else {
        return false;
    };
    let Some((maj, min)) = parse_major_minor(&dev_str) else {
        return false;
    };
    let Ok(md) = fs::metadata(node) else {
        return false;
    };
    md.file_type().is_char_device()
        && u64::from(libc::major(md.rdev())) == maj
        && u64::from(libc::minor(md.rdev())) == min
}

fn find_ch270_node() -> Option<PathBuf> {
    candidate_nodes(Path::new(SYSFS_HIDRAW_ROOT), Path::new(DEV_ROOT))
        .into_iter()
        .find(|(node, sys_dir)| node_matches_sysdev(node, sys_dir))
        .map(|(node, _)| node)
}

fn open_hidraw(path: &Path) -> io::Result<File> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "caminho hidraw contém byte NUL"))?;
    // SAFETY: c_path é C-string terminada em NUL válida durante a chamada; sem O_CREAT não precisa de modo.
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_WRONLY | libc::O_NONBLOCK | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: open retornou fd >= 0 recém-aberto e exclusivamente nosso; File assume posse (fecha no Drop).
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ErrorClass {
    Reconnect,
    Permission,
    Transient,
}

fn classify_error(err: &io::Error) -> ErrorClass {
    if let Some(errno) = err.raw_os_error() {
        if errno == libc::EACCES || errno == libc::EPERM {
            return ErrorClass::Permission;
        }
        if errno == libc::EAGAIN || errno == libc::EWOULDBLOCK || errno == libc::EINTR {
            return ErrorClass::Transient;
        }
        // ENODEV, EIO, ENXIO, EPIPE, ESHUTDOWN, ECONNRESET, ENOENT, EBADF, etc. -> reconectar.
        return ErrorClass::Reconnect;
    }
    match err.kind() {
        io::ErrorKind::PermissionDenied => ErrorClass::Permission,
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => ErrorClass::Transient,
        _ => ErrorClass::Reconnect,
    }
}

trait HidTransport {
    fn write_packet(&mut self, packet: &[u8; REPORT_LEN]) -> io::Result<usize>;
}

impl HidTransport for File {
    fn write_packet(&mut self, packet: &[u8; REPORT_LEN]) -> io::Result<usize> {
        self.write(packet)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteAction {
    Sent,
    Skipped,
    RetryNextTick,
    Reconnect(Duration),
    PermissionDenied(Duration),
}

struct UsbWriterState {
    backoff: Duration,
    last_sent: Option<[u8; REPORT_LEN]>,
    last_send_at: Option<Instant>,
    connected_since: Option<Instant>,
    transient_count: u32,
}

impl UsbWriterState {
    fn new() -> Self {
        Self {
            backoff: INITIAL_BACKOFF,
            last_sent: None,
            last_send_at: None,
            connected_since: None,
            transient_count: 0,
        }
    }

    fn clear_connection(&mut self) {
        self.last_sent = None;
        self.last_send_at = None;
        self.connected_since = None;
        self.transient_count = 0;
    }

    /// Chamado após abrir com sucesso um novo fd hidraw.
    /// Invalida o cache de dirty-check para forçar o envio imediato ao dispositivo (re)conectado.
    fn on_open_success(&mut self, now: Instant) {
        self.clear_connection();
        self.connected_since = Some(now);
    }

    fn advance_backoff(&mut self) -> Duration {
        let delay = self.backoff;
        self.backoff = self.backoff.saturating_mul(2).min(MAX_BACKOFF);
        delay
    }

    /// Após falha de descoberta ou de `open` (dispositivo ausente/sem permissão):
    /// limpa estado de conexão e devolve o próximo intervalo de espera exponencial.
    fn note_failed_attempt(&mut self) -> Duration {
        self.clear_connection();
        self.advance_backoff()
    }

    /// Conexão caiu (unplug, reset USB, `ENODEV`, write curto etc.).
    /// Reseta o backoff para 1s somente se a conexão anterior ficou estável por >= 30s.
    fn on_disconnect(&mut self, now: Instant) -> Duration {
        if let Some(since) = self.connected_since {
            if now.saturating_duration_since(since) >= STABLE_RESET {
                self.backoff = INITIAL_BACKOFF;
            }
        }
        self.clear_connection();
        self.advance_backoff()
    }

    /// Enquanto conectado e estável há >= 30s, garante que o backoff volta a 1s.
    fn maintain_stable_backoff(&mut self, now: Instant) {
        if let Some(since) = self.connected_since {
            if now.saturating_duration_since(since) >= STABLE_RESET {
                self.backoff = INITIAL_BACKOFF;
            }
        }
    }

    fn should_write(&self, packet: &[u8; REPORT_LEN], now: Instant, keepalive: Duration) -> bool {
        let Some(last) = self.last_sent else {
            return true;
        };
        if last != *packet {
            return true;
        }
        if keepalive.is_zero() {
            return false;
        }
        match self.last_send_at {
            Some(t) => now.saturating_duration_since(t) >= keepalive,
            None => true,
        }
    }

    fn service<T: HidTransport>(
        &mut self,
        transport: &mut T,
        packet: &[u8; REPORT_LEN],
        now: Instant,
        keepalive: Duration,
    ) -> WriteAction {
        if !self.should_write(packet, now, keepalive) {
            return WriteAction::Skipped;
        }
        match transport.write_packet(packet) {
            Ok(n) if n == REPORT_LEN => {
                self.last_sent = Some(*packet);
                self.last_send_at = Some(now);
                self.transient_count = 0;
                WriteAction::Sent
            }
            Ok(_) => {
                // Escrita curta ou Ok(0): endpoint em estado inconsistente -> fecha e reconecta.
                WriteAction::Reconnect(self.on_disconnect(now))
            }
            Err(err) => match classify_error(&err) {
                ErrorClass::Permission => WriteAction::PermissionDenied(self.on_disconnect(now)),
                ErrorClass::Reconnect => WriteAction::Reconnect(self.on_disconnect(now)),
                ErrorClass::Transient => {
                    self.transient_count = self.transient_count.saturating_add(1);
                    if self.transient_count > MAX_TRANSIENT_ERRORS {
                        WriteAction::Reconnect(self.on_disconnect(now))
                    } else {
                        WriteAction::RetryNextTick
                    }
                }
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastLog {
    None,
    Connected,
    NotFound,
    OpenPermission,
    OpenOther,
    DisconnectPoll,
    WritePermission,
    WriteIo,
}

fn duration_ms_u64(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Calcula timeout de poll em ms: teto de 50ms, e menor se o keepalive estiver mais próximo.
fn idle_poll_timeout_ms(last_send_at: Option<Instant>, now: Instant, keepalive: Duration) -> libc::c_int {
    let mut wait = IDLE_POLL_CAP;
    if !keepalive.is_zero() {
        if let Some(t) = last_send_at {
            let since = now.saturating_duration_since(t);
            let remaining = keepalive.saturating_sub(since);
            if remaining < wait {
                wait = remaining;
            }
        }
    }
    // Arredonda para cima para não acordar antes da hora em sub-milissegundos.
    let micros = wait.as_micros().saturating_add(999) / 1000;
    libc::c_int::try_from(micros).unwrap_or(50).clamp(1, 50)
}

fn usb_writer_loop(shared: Arc<SharedPacket>, keepalive: Duration, stop: Arc<AtomicBool>) {
    let mut transport: Option<File> = None;
    let mut state = UsbWriterState::new();
    let mut last_log = LastLog::None;

    while !stop.load(Ordering::Acquire) {
        if transport.is_none() {
            let candidate = find_ch270_node();
            match candidate {
                None => {
                    if last_log != LastLog::NotFound {
                        eprintln!("ch270: dispositivo 3633:0016 não encontrado; aguardando conexão USB");
                        last_log = LastLog::NotFound;
                    }
                    let delay = state.note_failed_attempt();
                    sleep_interruptible(delay, &stop);
                    continue;
                }
                Some(node) => match open_hidraw(&node) {
                    Ok(file) => {
                        let now = Instant::now();
                        state.on_open_success(now);
                        if last_log != LastLog::Connected {
                            eprintln!("ch270: conectado em {}", node.display());
                        }
                        last_log = LastLog::Connected;
                        transport = Some(file);
                        // Não dorme: vai direto ao loop conectado para enviar o pacote inicial.
                    }
                    Err(err) => {
                        let is_perm = matches!(classify_error(&err), ErrorClass::Permission);
                        let delay = state.note_failed_attempt();
                        if is_perm {
                            if last_log != LastLog::OpenPermission {
                                eprintln!(
                                    "ch270: sem permissão para abrir {} ({err}); instale a regra udev. Nova tentativa em {}s",
                                    node.display(),
                                    duration_ms_u64(delay) / 1000
                                );
                                last_log = LastLog::OpenPermission;
                            }
                        } else if last_log != LastLog::OpenOther {
                            eprintln!(
                                "ch270: falha ao abrir {} ({err}); nova tentativa em {}s",
                                node.display(),
                                duration_ms_u64(delay) / 1000
                            );
                            last_log = LastLog::OpenOther;
                        }
                        sleep_interruptible(delay, &stop);
                        continue;
                    }
                },
            }
        }

        // Loop conectado: `transport` é Some (garantido acima; checado sem unwrap).
        let mut poll_ok = true;
        if let Some(file) = transport.as_ref() {
            let now = Instant::now();
            let timeout_ms = idle_poll_timeout_ms(state.last_send_at, now, keepalive);
            let mut pfd = libc::pollfd {
                fd: file.as_raw_fd(),
                events: 0, // só queremos POLLERR/POLLHUP/POLLNVAL (que o kernel sempre reporta)
                revents: 0,
            };
            // SAFETY: pfd é um único pollfd válido na stack referenciando fd aberto por `file`.
            let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue; // sinal chegou: volta ao topo e verifica `stop`
                }
                poll_ok = false;
            } else if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                poll_ok = false;
            }
        }

        if !poll_ok {
            // Fecha fd antigo via RAII imediatamente (sem vazar descritor nem reutilizar nó morto).
            drop(transport.take());
            let now = Instant::now();
            let delay = state.on_disconnect(now);
            if last_log != LastLog::DisconnectPoll {
                eprintln!(
                    "ch270: desconexão/reset USB detectado; reconectando (próxima tentativa em {}s)",
                    duration_ms_u64(delay) / 1000
                );
                last_log = LastLog::DisconnectPoll;
            }
            sleep_interruptible(delay, &stop);
            continue;
        }

        if stop.load(Ordering::Acquire) {
            break;
        }

        let mut next_action: Option<WriteAction> = None;
        if let Some(file) = transport.as_mut() {
            let packet = shared.snapshot();
            let now = Instant::now();
            state.maintain_stable_backoff(now);
            next_action = Some(state.service(file, &packet, now, keepalive));
        }

        match next_action {
            Some(WriteAction::Sent) | Some(WriteAction::Skipped) | None => {}
            Some(WriteAction::RetryNextTick) => {
                // Transitório (EAGAIN/EINTR): a próxima iteração já bloqueia em poll (<=50ms),
                // portanto não há spin nem busy-wait.
            }
            Some(WriteAction::PermissionDenied(delay)) => {
                drop(transport.take());
                if last_log != LastLog::WritePermission {
                    eprintln!(
                        "ch270: permissão negada durante escrita USB ({delay:?}); verifique a regra udev. Reconectando..."
                    );
                    last_log = LastLog::WritePermission;
                }
                sleep_interruptible(delay, &stop);
            }
            Some(WriteAction::Reconnect(delay)) => {
                drop(transport.take());
                if last_log != LastLog::WriteIo {
                    eprintln!(
                        "ch270: erro de E/S na escrita USB; fechando e reconectando (próxima tentativa em {}s)",
                        duration_ms_u64(delay) / 1000
                    );
                    last_log = LastLog::WriteIo;
                }
                sleep_interruptible(delay, &stop);
            }
        }
    }
    // `transport` (se Some) e `state` são dropados aqui, fechando o fd via RAII.
    drop(transport);
}

/// Cria a thread escritora USB. Em falha de `spawn` retorna `Err` para `main` tratar sem pânico.
pub fn spawn_usb_writer(
    shared: Arc<SharedPacket>,
    keepalive: Duration,
    stop: Arc<AtomicBool>,
) -> io::Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("ch270-usb".to_string())
        .stack_size(128 * 1024)
        .spawn(move || usb_writer_loop(shared, keepalive, stop))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::fs::File as FsFile;
    use std::io::Write as IoWrite;

    const REAL_UEVENT: &str = "\
DRIVER=hid-generic
HID_ID=0003:00003633:00000016
HID_NAME=DC CH270-DIGITAL
HID_PHYS=usb-0000:00:10.0-2.4/input0
HID_UNIQ=0F615A2405A7
MODALIAS=hid:b0003g0001v00003633p00000016
";

    #[test]
    fn uevent_parser_matches_real_ch270_and_tolerates_leading_zeros_and_crlf() {
        assert!(is_ch270_uevent(REAL_UEVENT));
        assert!(is_ch270_uevent("HID_ID=0003:3633:0016\n"));
        assert!(is_ch270_uevent("HID_ID=0003:3633:0016\r\n"));
        assert!(is_ch270_uevent("  HID_ID=0003:03633:00016  \n"));
        assert!(is_ch270_uevent("HID_NAME=Other\nHID_ID=0003:00003633:00000016\n"));
    }

    #[test]
    fn uevent_parser_rejects_wrong_vid_pid_bus_or_malformed() {
        let bad = [
            "HID_ID=0003:0000046D:0000C52B\n", // Logitech receiver real desta máquina
            "HID_ID=0003:0000046D:0000404D\n", // K400 real
            "HID_ID=0018:00003633:00000016\n", // I2C-HID bus
            "HID_ID=0003:00003633:00000017\n", // PID diferente (CH370 etc.)
            "HID_ID=0003:00003634:00000016\n",
            "HID_ID=0003:3633\n",
            "HID_ID=0003:3633:0016:extra\n",
            "HID_ID=0003::0016\n",
            "HID_ID=0003:zzzz:0016\n",
            "HID_ID=0003:100003633:0016\n", // overflow u32
            "hid_id=0003:3633:0016\n",      // chave case-sensitive do kernel
            "",
        ];
        for s in bad {
            assert!(!is_ch270_uevent(s), "deveria rejeitar {s:?}");
        }
    }

    #[test]
    fn major_minor_parser_is_strict() {
        assert_eq!(parse_major_minor("243:1\n"), Some((243, 1)));
        assert_eq!(parse_major_minor(" 243:12 \n"), Some((243, 12)));
        assert_eq!(parse_major_minor("243"), None);
        assert_eq!(parse_major_minor(":1"), None);
        assert_eq!(parse_major_minor("243:"), None);
        assert_eq!(parse_major_minor("-1:2"), None);
        assert_eq!(parse_major_minor("a:b"), None);
        assert_eq!(parse_major_minor("1:2:3"), None);
    }

    fn write_text(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("mkdir test parent");
        }
        let mut f = FsFile::create(path).expect("create test file");
        f.write_all(content.as_bytes()).expect("write test file");
    }

    #[test]
    fn candidate_nodes_finds_ch270_among_other_hidraw_devices_sorted() {
        let root = std::env::temp_dir().join(format!(
            "deepcool_usb_test_{}_{:?}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let sys = root.join("sys");
        let dev = root.join("dev");
        fs::create_dir_all(&sys).expect("mkdir sys");

        // Simula layout real: Logitech em hidraw0, CH270 em hidraw10 e hidraw2, outro em hidraw3.
        write_text(&sys.join("hidraw0/device/uevent"), "HID_ID=0003:0000046D:0000C52B\n");
        write_text(&sys.join("hidraw10/device/uevent"), REAL_UEVENT);
        write_text(&sys.join("hidraw2/device/uevent"), "HID_ID=0003:00003633:00000016\n");
        write_text(&sys.join("hidraw3/device/uevent"), "HID_ID=0003:0000046D:0000404D\n");
        write_text(&sys.join("hidrawx/device/uevent"), REAL_UEVENT); // nome inválido ignorado

        let candidates = candidate_nodes(&sys, &dev);
        assert_eq!(
            candidates,
            vec![
                (dev.join("hidraw2"), sys.join("hidraw2")),
                (dev.join("hidraw10"), sys.join("hidraw10")),
            ]
        );
        // Sem nó em /dev criado, validação rdev rejeita com segurança (sem panic).
        assert!(!node_matches_sysdev(&dev.join("hidraw2"), &sys.join("hidraw2")));

        fs::remove_dir_all(&root).ok();
    }

    use std::time::SystemTime;

    struct MockTransport {
        scripted: VecDeque<io::Result<usize>>,
        writes: Vec<[u8; REPORT_LEN]>,
    }

    impl MockTransport {
        fn new(scripted: Vec<io::Result<usize>>) -> Self {
            Self {
                scripted: scripted.into_iter().collect(),
                writes: Vec::new(),
            }
        }
    }

    impl HidTransport for MockTransport {
        fn write_packet(&mut self, packet: &[u8; REPORT_LEN]) -> io::Result<usize> {
            self.writes.push(*packet);
            self.scripted.pop_front().unwrap_or(Ok(REPORT_LEN))
        }
    }

    fn pkt(tag: u8) -> [u8; REPORT_LEN] {
        let mut p = [0u8; REPORT_LEN];
        p[0] = tag;
        p
    }

    #[test]
    fn dirty_check_and_keepalive_behaviour() {
        let t0 = Instant::now();
        let mut st = UsbWriterState::new();
        st.on_open_success(t0);
        let mut tr = MockTransport::new((0..10).map(|_| Ok(REPORT_LEN)).collect());
        let keepalive = Duration::from_secs(5);
        let p = pkt(1);

        // 1º pacote após conectar sempre envia, mesmo que o conteúdo seja o inicial.
        assert_eq!(st.service(&mut tr, &p, t0, keepalive), WriteAction::Sent);
        assert_eq!(tr.writes.len(), 1);

        // Pacote idêntico antes do keepalive é pulado (dirty-check, zero USB writes).
        assert_eq!(
            st.service(&mut tr, &p, t0 + Duration::from_secs(4), keepalive),
            WriteAction::Skipped
        );
        assert_eq!(tr.writes.len(), 1);

        // Keepalive vencido reenvia pacote idêntico.
        assert_eq!(
            st.service(&mut tr, &p, t0 + Duration::from_secs(5), keepalive),
            WriteAction::Sent
        );
        assert_eq!(tr.writes.len(), 2);

        // Mudança de conteúdo envia imediatamente (sem esperar keepalive).
        let p2 = pkt(2);
        assert_eq!(
            st.service(&mut tr, &p2, t0 + Duration::from_millis(5100), keepalive),
            WriteAction::Sent
        );
        assert_eq!(tr.writes.len(), 3);

        // keepalive = 0 => envio estrito por mudança, nunca reenvio idêntico.
        assert_eq!(
            st.service(&mut tr, &p2, t0 + Duration::from_secs(3600), Duration::ZERO),
            WriteAction::Skipped
        );
        assert_eq!(tr.writes.len(), 3);
    }

    #[test]
    fn backoff_progression_cap_and_stable_connection_reset() {
        let t0 = Instant::now();
        let mut st = UsbWriterState::new();

        // Sequência desconectado: 1 -> 2 -> 4 -> 8 -> 16 -> 30 -> 30 ...
        let expected = [1, 2, 4, 8, 16, 30, 30, 30];
        for sec in expected {
            assert_eq!(st.note_failed_attempt(), Duration::from_secs(sec));
        }

        // Conecta, mas cai antes de 30s: mantém o teto (30s) em vez de resetar.
        st.on_open_success(t0);
        assert_eq!(st.on_disconnect(t0 + Duration::from_secs(10)), Duration::from_secs(30));
        assert_eq!(st.note_failed_attempt(), Duration::from_secs(30));

        // Conecta e fica estável >= 30s: mantém/reset automático para 1s.
        st.on_open_success(t0 + Duration::from_secs(30));
        st.maintain_stable_backoff(t0 + Duration::from_secs(59)); // 29s ainda não reseta
        assert_eq!(st.backoff, Duration::from_secs(30));
        st.maintain_stable_backoff(t0 + Duration::from_secs(60)); // 30s exatos -> reseta
        assert_eq!(st.backoff, Duration::from_secs(1));

        // Se cair direto sem passar pelo maintain, on_disconnect também reseta por estabilidade.
        st.backoff = Duration::from_secs(16);
        st.on_open_success(t0 + Duration::from_secs(100));
        assert_eq!(
            st.on_disconnect(t0 + Duration::from_secs(131)),
            Duration::from_secs(1), // conexão estável >= 30s já reconecta em 1s
        );
        assert_eq!(st.backoff, Duration::from_secs(2));
    }

    #[test]
    fn reconnect_short_write_and_permission_and_transient_errors() {
        let t0 = Instant::now();
        let mut st = UsbWriterState::new();
        st.on_open_success(t0);
        let p = pkt(7);
        let ka = Duration::from_secs(5);

        // Escrita curta (Ok(10)) -> reconexão imediata com backoff.
        let mut tr_short = MockTransport::new(vec![Ok(10)]);
        assert_eq!(
            st.service(&mut tr_short, &p, t0, ka),
            WriteAction::Reconnect(Duration::from_secs(1))
        );
        assert_eq!(st.connected_since, None);
        assert!(st.last_sent.is_none());

        // Escrita zero (Ok(0)) -> reconexão.
        st.on_open_success(t0);
        let mut tr_zero = MockTransport::new(vec![Ok(0)]);
        assert!(matches!(st.service(&mut tr_zero, &p, t0, ka), WriteAction::Reconnect(_)));

        // EACCES / EPERM -> PermissionDenied.
        for code in [libc::EACCES, libc::EPERM] {
            st.on_open_success(t0);
            let mut tr = MockTransport::new(vec![Err(io::Error::from_raw_os_error(code))]);
            assert!(matches!(st.service(&mut tr, &p, t0, ka), WriteAction::PermissionDenied(_)));
        }

        // ENODEV / EIO / EPIPE / ESHUTDOWN / ECONNRESET / ENXIO / EBADF -> Reconnect.
        for code in [
            libc::ENODEV,
            libc::EIO,
            libc::EPIPE,
            libc::ESHUTDOWN,
            libc::ECONNRESET,
            libc::ENXIO,
            libc::EBADF,
        ] {
            st.on_open_success(t0);
            let mut tr = MockTransport::new(vec![Err(io::Error::from_raw_os_error(code))]);
            assert!(
                matches!(st.service(&mut tr, &p, t0, ka), WriteAction::Reconnect(_)),
                "errno {code} deveria reconectar"
            );
        }

        // EAGAIN repetido: transitório até MAX_TRANSIENT_ERRORS, depois reconecta; sucesso zera contador.
        st.on_open_success(t0);
        let eagain = || Err(io::Error::from_raw_os_error(libc::EAGAIN));
        let mut script = Vec::new();
        for _ in 0..MAX_TRANSIENT_ERRORS {
            script.push(eagain());
        }
        script.push(Ok(REPORT_LEN));
        for _ in 0..MAX_TRANSIENT_ERRORS {
            script.push(eagain());
        }
        let mut tr = MockTransport::new(script);
        for i in 0..MAX_TRANSIENT_ERRORS {
            assert_eq!(
                st.service(&mut tr, &p, t0 + Duration::from_millis(u64::from(i) * 50), ka),
                WriteAction::RetryNextTick
            );
        }
        // Sucesso zera transient_count.
        assert_eq!(st.service(&mut tr, &p, t0 + Duration::from_secs(2), ka), WriteAction::Sent);
        assert_eq!(st.transient_count, 0);

        // Estoura o limite consecutivo -> reconecta.
        st.on_open_success(t0);
        let mut tr_fail = MockTransport::new((0..=MAX_TRANSIENT_ERRORS).map(|_| eagain()).collect());
        for _ in 0..MAX_TRANSIENT_ERRORS {
            assert_eq!(st.service(&mut tr_fail, &p, t0, ka), WriteAction::RetryNextTick);
        }
        assert!(matches!(st.service(&mut tr_fail, &p, t0, ka), WriteAction::Reconnect(_)));
    }

    #[test]
    fn idle_poll_timeout_never_zero_spins_and_respects_keepalive() {
        let t0 = Instant::now();
        // Sem pacote enviado ainda -> timeout cheio de 50ms.
        assert_eq!(idle_poll_timeout_ms(None, t0, Duration::from_secs(5)), 50);
        // Keepalive em 5s -> teto de 50ms.
        assert_eq!(
            idle_poll_timeout_ms(Some(t0), t0 + Duration::from_secs(1), Duration::from_secs(5)),
            50
        );
        // Keepalive faltam 12.3ms -> arredonda para cima (13ms), nunca 0 nem negativo.
        let now = t0 + Duration::from_millis(4987) + Duration::from_micros(700);
        assert_eq!(idle_poll_timeout_ms(Some(t0), now, Duration::from_secs(5)), 13);
        // Keepalive já vencido -> 1ms (reavalia imediatamente sem ficar preso em poll longo).
        assert_eq!(
            idle_poll_timeout_ms(Some(t0), t0 + Duration::from_secs(10), Duration::from_secs(5)),
            1
        );
    }

    #[test]
    fn shared_packet_publish_and_snapshot_roundtrip() {
        let sp = SharedPacket::new(pkt(1));
        assert_eq!(sp.snapshot(), pkt(1));
        sp.publish(pkt(99));
        assert_eq!(sp.snapshot(), pkt(99));
    }
}
