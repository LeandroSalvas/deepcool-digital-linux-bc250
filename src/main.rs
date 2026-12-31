//! Daemon dedicado para AMD BC-250 + DeepCool CH270 (`3633:0016`).
//!
//! Garantias do loop principal:
//! - Zero alocação de heap por ciclo (sensores via `pread` em FDs pré-abertos, buffers na stack).
//! - Zero `panic`/`unwrap`/`expect` em produção; `Result`/`Option` com fallback seguro.
//! - Zero `join` bloqueante em threads de I/O (USB `write()` pode bloquear até 5s no kernel).
//! - `SIGINT`/`SIGTERM` acordam `poll` via self-pipe e retornam `ExitCode` normalmente de `main`.

#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

mod cli;
mod protocol;
mod sensors;
mod signals;
mod sysutil;
mod usb;

use std::process::ExitCode;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

use cli::{CliError, Config, Mode};
use protocol::{AutoRotator, Page};

/// Intervalo máximo de espera em `poll` do loop principal (responsividade de shutdown e rotação).
const MAIN_POLL_MAX: Duration = Duration::from_millis(50);

fn poll_timeout_ms_ceil(d: Duration) -> libc::c_int {
    if d.is_zero() {
        return 0;
    }
    let micros = d.as_micros().saturating_add(999) / 1000;
    let capped = micros.min(u128::from(u32::MAX));
    libc::c_int::try_from(capped).unwrap_or(50).max(1)
}

fn run(cfg: Config) -> ExitCode {
    let stop = Arc::new(AtomicBool::new(false));

    let sig_guard = match signals::SignalGuard::install(Arc::clone(&stop)) {
        Ok(g) => g,
        Err(err) => {
            eprintln!("erro: não foi possível instalar tratamento de sinais ({err})");
            return ExitCode::from(1);
        }
    };

    // Worker VRM lento (I²C de 15–35ms fora do loop principal) + leitura inicial síncrona.
    let vrm = sensors::vrm::spawn_vrm_worker(Arc::clone(&stop));

    // Hub rápido: descobre hwmon por `name`/label, pré-abre FDs e aquece baselines.
    let mut hub = sensors::SensorHub::new(cfg.fan_label.clone());
    hub.prime(&vrm);
    let mut metrics = hub.sample(&vrm);

    let mut rotator = AutoRotator::new();
    let mut current_page: Page = match cfg.mode.fixed_page() {
        Some(p) => p,
        None => rotator.current(),
    };

    let initial_packet = protocol::build_packet(current_page, &metrics, cfg.fahrenheit);
    let shared = Arc::new(usb::SharedPacket::new(initial_packet));

    // A thread escritora USB roda em background; NÃO fazemos `join` no shutdown porque
    // `write()` pode estar bloqueado em transação USB no kernel (até 5s). Ao retornar de
    // `main`, o runtime encerra o processo (`exit_group`) fechando todos os FDs atomicamente.
    let usb_thread = match usb::spawn_usb_writer(Arc::clone(&shared), cfg.keepalive, Arc::clone(&stop)) {
        Ok(handle) => handle,
        Err(err) => {
            eprintln!("erro fatal: não foi possível criar thread USB ({err})");
            stop.store(true, Ordering::Release);
            drop(sig_guard);
            return ExitCode::from(1);
        }
    };

    eprintln!(
        "bc250-ch270: iniciado (modo={:?}, update={}ms, página={}s, keepalive={}s, °{})",
        cfg.mode,
        cfg.update.as_millis(),
        cfg.page_interval.as_secs(),
        cfg.keepalive.as_secs(),
        if cfg.fahrenheit { "F" } else { "C" }
    );

    let mut last_sensor_at = Instant::now();
    let mut page_since = Instant::now();

    loop {
        // 1. Aguarda evento de sinal ou timeout curto via `poll` (bloqueio no kernel, zero spin).
        let now = Instant::now();
        let until_sensor = cfg.update.saturating_sub(now.saturating_duration_since(last_sensor_at));
        let until_page = if cfg.mode == Mode::Auto {
            cfg.page_interval
                .saturating_sub(now.saturating_duration_since(page_since))
        } else {
            MAIN_POLL_MAX
        };
        let wait = until_sensor.min(until_page).min(MAIN_POLL_MAX);

        let mut pfd = libc::pollfd {
            fd: sig_guard.read_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: pfd é um pollfd único válido na stack, com fd pertencente a sig_guard.
        unsafe {
            libc::poll(&mut pfd, 1, poll_timeout_ms_ceil(wait));
        }

        // 2. Ordem correta do self-pipe: drena o pipe primeiro, depois lê a flag atômica.
        sig_guard.drain();
        if stop.load(Ordering::Acquire) {
            break;
        }

        let now = Instant::now();
        let mut should_publish = false;

        // 3. Rotação de páginas no modo `auto` (avança por tempo monotônico decorrido).
        if cfg.mode.fixed_page().is_none() {
            let elapsed = now.saturating_duration_since(page_since);
            if elapsed >= cfg.page_interval {
                let (next_page, remainder) = rotator.advance(elapsed, cfg.page_interval);
                if next_page != current_page {
                    current_page = next_page;
                    should_publish = true;
                }
                page_since = now.checked_sub(remainder).unwrap_or(now);
            }
        }

        // 4. Atualização periódica de sensores rápidos (sem alocação, sem I²C lento).
        if now.saturating_duration_since(last_sensor_at) >= cfg.update {
            metrics = hub.sample(&vrm);
            last_sensor_at = now;
            should_publish = true;
        }

        // 5. Publica no slot da thread USB (dirty-check e keepalive acontecem na thread escritora).
        if should_publish {
            let packet = protocol::build_packet(current_page, &metrics, cfg.fahrenheit);
            shared.publish(packet);
        }
    }

    // Desligamento gracioso e determinístico:
    // - Sinaliza `stop` para worker VRM e thread USB saírem no próximo ponto seguro.
    // - Desregistra handlers de sinal (restaura disposição padrão) e fecha o pipe via RAII.
    // - Descarta `JoinHandle` da thread USB (detach não-bloqueante) em vez de `join` infinito.
    stop.store(true, Ordering::Release);
    drop(sig_guard);
    drop(usb_thread);
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let cfg = match cli::parse_from(std::env::args().skip(1)) {
        Ok(cfg) => cfg,
        Err(CliError::Help) => {
            print!("{}", cli::HELP_TEXT);
            return ExitCode::SUCCESS;
        }
        Err(CliError::Version) => {
            print!("{}", cli::VERSION_TEXT);
            return ExitCode::SUCCESS;
        }
        Err(err @ CliError::Invalid(_)) => {
            eprintln!("{err}");
            return ExitCode::from(2);
        }
    };
    run(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poll_timeout_conversion_rounds_up_and_clamps_minimum() {
        assert_eq!(poll_timeout_ms_ceil(Duration::ZERO), 0);
        assert_eq!(poll_timeout_ms_ceil(Duration::from_micros(1)), 1);
        assert_eq!(poll_timeout_ms_ceil(Duration::from_micros(1000)), 1);
        assert_eq!(poll_timeout_ms_ceil(Duration::from_micros(1001)), 2);
        assert_eq!(poll_timeout_ms_ceil(Duration::from_millis(50)), 50);
    }
}
