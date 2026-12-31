//! Monitoramento do `bc250_vrm` em thread própria e cadência reduzida.
//!
//! Por que thread separada: cada leitura do `bc250_vrm` faz transação I²C/SMBus real
//! (medimos 15–35 ms de latência e picos de 72 ms). No loop principal isso atrasaria
//! o painel USB. Além disso o master Nuvoton pode travar (wedge) devolvendo palavra
//! stale `797` em todos os registradores (797 °C, 0.797 V etc.).
//!
//! Estratégia anti-wedge:
//! - Cross-check de `in0_input` (`VIN`, mV) na faixa `9.0..=14.0 V` quando disponível.
//! - Temperaturas válidas somente em `1.0..=150.0 °C` (rejeita 797 °C).
//! - Potência do rail GPU válida somente em `0..=250 W`.
//! - Amostras inválidas são descartadas; os `AtomicI32` guardam o último valor válido.
//! - Em falhas consecutivas recarrega descoberta (`hwmonN` pode mudar ao recarregar módulo).

use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, AtomicI32, Ordering},
    Arc,
};
use std::thread;
use std::time::Duration;

use crate::sysutil::sleep_interruptible;

use super::hwmon::{collect_channels, discover_named_dirs, find_by_label, FileSensor, HWMON_ROOT};
use super::io::{mc_to_celsius_checked, uw_to_watts_checked};

const NONE_TEMP_MC: i32 = i32::MIN;
const NONE_POWER_MW: i32 = -1;
const VRM_INTERVAL: Duration = Duration::from_secs(2);

pub fn valid_vrm_temp_mc(mc: i64) -> Option<i32> {
    if (1_000..=150_000).contains(&mc) {
        i32::try_from(mc).ok()
    } else {
        None
    }
}

pub fn valid_vrm_power_uw_to_mw(uw: u64) -> Option<i32> {
    if uw <= 250_000_000 {
        i32::try_from(uw / 1000).ok()
    } else {
        None
    }
}

pub fn valid_vin_mv(vin_mv: i64) -> bool {
    (9_000..=14_000).contains(&vin_mv)
}

pub fn select_vrm_temp_c(cpu_mc: i32, gpu_mc: i32) -> Option<f32> {
    let a = if cpu_mc == NONE_TEMP_MC {
        None
    } else {
        Some(i64::from(cpu_mc))
    };
    let b = if gpu_mc == NONE_TEMP_MC {
        None
    } else {
        Some(i64::from(gpu_mc))
    };
    let chosen = match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }?;
    mc_to_celsius_checked(chosen, 1_000, 150_000)
}

pub fn power_mw_to_watts(mw: i32) -> Option<u32> {
    if mw < 0 {
        return None;
    }
    let mw_u64 = u64::try_from(mw).ok()?;
    uw_to_watts_checked(mw_u64.saturating_mul(1000), 250)
}

/// Estado compartilhado sem locks, escrito só pelo worker VRM e lido pelo loop principal.
pub struct VrmShared {
    cpu_temp_mc: AtomicI32,
    gpu_temp_mc: AtomicI32,
    gpu_power_mw: AtomicI32,
}

impl VrmShared {
    pub const fn new() -> Self {
        Self {
            cpu_temp_mc: AtomicI32::new(NONE_TEMP_MC),
            gpu_temp_mc: AtomicI32::new(NONE_TEMP_MC),
            gpu_power_mw: AtomicI32::new(NONE_POWER_MW),
        }
    }

    pub fn best_temp_c(&self) -> Option<f32> {
        select_vrm_temp_c(
            self.cpu_temp_mc.load(Ordering::Relaxed),
            self.gpu_temp_mc.load(Ordering::Relaxed),
        )
    }

    pub fn gpu_rail_power_w(&self) -> Option<u32> {
        power_mw_to_watts(self.gpu_power_mw.load(Ordering::Relaxed))
    }
}

struct VrmChannels {
    temp_cpu: Option<FileSensor>,
    temp_gpu: Option<FileSensor>,
    power_gpu: Option<FileSensor>,
    vin: Option<FileSensor>,
}

impl VrmChannels {
    fn discover(root: &Path) -> Option<Self> {
        let dir = discover_named_dirs(root).bc250_vrm?;
        let temps = collect_channels(&dir, "temp", 1..=8);
        let powers = collect_channels(&dir, "power", 1..=8);
        let ins = collect_channels(&dir, "in", 0..=8);

        let temp_cpu_idx = find_by_label(&temps, "CPU VRM Temp").unwrap_or(1);
        let temp_gpu_idx = find_by_label(&temps, "GPU VRM Temp").unwrap_or(2);
        let power_gpu_idx = find_by_label(&powers, "GPU Power").unwrap_or(2);
        let vin_idx = find_by_label(&ins, "VIN").unwrap_or(0);

        Some(Self {
            temp_cpu: FileSensor::from_dir_channel(&dir, "temp", temp_cpu_idx),
            temp_gpu: FileSensor::from_dir_channel(&dir, "temp", temp_gpu_idx),
            power_gpu: FileSensor::from_dir_channel(&dir, "power", power_gpu_idx),
            vin: FileSensor::from_dir_channel(&dir, "in", vin_idx),
        })
    }

    /// Lê um lote do VRM; só atualiza os atômicos com valores que passaram na sanidade.
    /// Retorna `true` se o lote foi aceito (pelo menos uma leitura válida e VIN plausível).
    fn read_into(&self, shared: &VrmShared) -> bool {
        let mut scratch = [0u8; 64];

        if let Some(vin_sensor) = self.vin.as_ref() {
            let vin_ok = vin_sensor.read_i64(&mut scratch).is_some_and(valid_vin_mv);
            if !vin_ok {
                return false;
            }
        }

        let mut any_ok = false;
        if let Some(sensor) = self.temp_cpu.as_ref() {
            if let Some(v) = sensor.read_i64(&mut scratch).and_then(valid_vrm_temp_mc) {
                shared.cpu_temp_mc.store(v, Ordering::Relaxed);
                any_ok = true;
            }
        }
        if let Some(sensor) = self.temp_gpu.as_ref() {
            if let Some(v) = sensor.read_i64(&mut scratch).and_then(valid_vrm_temp_mc) {
                shared.gpu_temp_mc.store(v, Ordering::Relaxed);
                any_ok = true;
            }
        }
        if let Some(sensor) = self.power_gpu.as_ref() {
            if let Some(v) = sensor.read_u64(&mut scratch).and_then(valid_vrm_power_uw_to_mw) {
                shared.gpu_power_mw.store(v, Ordering::Relaxed);
                any_ok = true;
            }
        }
        any_ok
    }
}

fn worker_loop(mut channels: Option<VrmChannels>, shared: Arc<VrmShared>, stop: Arc<AtomicBool>) {
    let mut failures: u32 = 0;
    while !stop.load(Ordering::Acquire) {
        sleep_interruptible(VRM_INTERVAL, &stop);
        if stop.load(Ordering::Acquire) {
            return;
        }

        if channels.is_none() {
            channels = VrmChannels::discover(Path::new(HWMON_ROOT));
            failures = 0;
            continue;
        }

        let ok = channels.as_ref().is_some_and(|ch| ch.read_into(&shared));
        if ok {
            failures = 0;
        } else {
            failures = failures.saturating_add(1);
            if failures >= 3 {
                // Descarta File antigos (RAII fecha FDs) para re-descobrir o hwmonN.
                drop(channels.take());
                failures = 0;
            }
        }
    }
}

/// Faz uma leitura inicial síncrona (apenas no startup) e inicia o worker lento.
/// Nunca entra em pânico; se a thread falhar ao nascer, mantém os últimos valores lidos.
pub fn spawn_vrm_worker(stop: Arc<AtomicBool>) -> Arc<VrmShared> {
    let shared = Arc::new(VrmShared::new());
    let channels = VrmChannels::discover(Path::new(HWMON_ROOT));
    if let Some(ch) = channels.as_ref() {
        ch.read_into(&shared);
    }

    let shared_worker = Arc::clone(&shared);
    let stop_worker = Arc::clone(&stop);
    if let Err(err) = thread::Builder::new()
        .name("bc250-vrm".to_string())
        .stack_size(64 * 1024)
        .spawn(move || worker_loop(channels, shared_worker, stop_worker))
    {
        eprintln!("aviso: não foi possível iniciar thread do bc250_vrm ({err}); usando valores já lidos");
    }

    shared
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::io::Write;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "deepcool_vrm_{tag}_{}_{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&p).expect("mkdir");
        p
    }

    fn write(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().expect("has parent")).expect("mkdir parent");
        let mut f = File::create(path).expect("create");
        f.write_all(content.as_bytes()).expect("write");
    }

    #[test]
    fn temp_sanity_rejects_797_wedge_and_accepts_real_range() {
        assert_eq!(valid_vrm_temp_mc(45_000), Some(45_000));
        assert_eq!(valid_vrm_temp_mc(47_000), Some(47_000));
        assert_eq!(valid_vrm_temp_mc(797_000), None);
        assert_eq!(valid_vrm_temp_mc(797), None); // se driver devolver cru em m°C
        assert_eq!(valid_vrm_temp_mc(0), None);
        assert_eq!(valid_vrm_temp_mc(-5_000), None);
        assert_eq!(valid_vrm_temp_mc(151_000), None);
        assert_eq!(valid_vrm_temp_mc(i64::MAX), None);
    }

    #[test]
    fn vin_crosscheck_and_power_sanity() {
        assert!(valid_vin_mv(11_900));
        assert!(!valid_vin_mv(797)); // SMBus wedged devolvendo 797 mV
        assert!(!valid_vin_mv(15_000));
        assert!(!valid_vin_mv(0));

        assert_eq!(valid_vrm_power_uw_to_mw(13_594_500), Some(13_594));
        assert_eq!(valid_vrm_power_uw_to_mw(300_000_000), None);
        assert_eq!(power_mw_to_watts(13_594), Some(14));
        assert_eq!(power_mw_to_watts(NONE_POWER_MW), None);
    }

    #[test]
    fn best_temp_selection_handles_partial_validity() {
        assert_eq!(select_vrm_temp_c(NONE_TEMP_MC, NONE_TEMP_MC), None);
        assert_eq!(select_vrm_temp_c(45_000, NONE_TEMP_MC), Some(45.0));
        assert_eq!(select_vrm_temp_c(NONE_TEMP_MC, 47_500), Some(47.5));
        assert_eq!(select_vrm_temp_c(45_000, 47_000), Some(47.0));
    }

    #[test]
    fn batch_rejects_wedged_vin_and_keeps_last_valid_atomics() {
        let root = temp_dir("wedge");
        let hw = root.join("hwmon4");
        write(&hw.join("name"), "bc250_vrm\n");
        write(&hw.join("temp1_input"), "45000\n");
        write(&hw.join("temp1_label"), "CPU VRM Temp\n");
        write(&hw.join("temp2_input"), "47000\n");
        write(&hw.join("temp2_label"), "GPU VRM Temp\n");
        write(&hw.join("power2_input"), "13594500\n");
        write(&hw.join("power2_label"), "GPU Power\n");
        write(&hw.join("in0_input"), "11900\n");
        write(&hw.join("in0_label"), "VIN (12V Input)\n");
        // Muda raiz HWMON para diretório de teste construindo VrmChannels diretamente:
        let dir = &hw;
        let ch = VrmChannels {
            temp_cpu: FileSensor::from_dir_channel(dir, "temp", 1),
            temp_gpu: FileSensor::from_dir_channel(dir, "temp", 2),
            power_gpu: FileSensor::from_dir_channel(dir, "power", 2),
            vin: FileSensor::from_dir_channel(dir, "in", 0),
        };
        let shared = VrmShared::new();
        assert!(ch.read_into(&shared));
        assert_eq!(shared.best_temp_c(), Some(47.0));
        assert_eq!(shared.gpu_rail_power_w(), Some(14));

        // Simula travamento SMBus devolvendo 797 em tudo: deve rejeitar tudo e preservar último válido.
        write(&hw.join("temp1_input"), "797000\n");
        write(&hw.join("temp2_input"), "797000\n");
        write(&hw.join("power2_input"), "797\n");
        write(&hw.join("in0_input"), "797\n");
        assert!(!ch.read_into(&shared));
        assert_eq!(shared.best_temp_c(), Some(47.0));
        assert_eq!(shared.gpu_rail_power_w(), Some(14));

        fs::remove_dir_all(&root).ok();
    }
}
