//! Pequenos utilitários de sistema: mutex imune a envenenamento e sleep interrompível sem busy-wait.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex, MutexGuard,
};
use std::time::{Duration, Instant};

/// Obtém guarda do `Mutex` mesmo em caso de poisoning (nunca chama `unwrap`).
pub fn lock_unpoison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Dorme por `duration` em fatias de no máximo 50 ms, verificando `stop`.
/// Usa `poll(NULL, 0, timeout)` — bloqueia no kernel (sem spin e sem alocação)
/// e acorda imediatamente se um sinal interromper a syscall (`EINTR`).
pub fn sleep_interruptible(duration: Duration, stop: &AtomicBool) {
    if duration.is_zero() {
        return;
    }
    let deadline = Instant::now() + duration;
    loop {
        if stop.load(Ordering::Acquire) {
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let remaining = deadline.saturating_duration_since(now);
        let slice = remaining.min(Duration::from_millis(50));
        let ms = i32::try_from(slice.as_millis()).unwrap_or(50).max(1);
        // SAFETY: fds é NULL e nfds = 0 — poll apenas aguarda timeout (ou EINTR por sinal).
        unsafe {
            libc::poll(std::ptr::null_mut(), 0, ms);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn lock_unpoison_recovers_poisoned_mutex() {
        let m = Mutex::new(42u32);
        let cloned = std::thread::scope(|s| {
            let handle = s.spawn(|| {
                let _guard = m.lock().unwrap_or_else(|e| e.into_inner());
                panic!("intentional poison for test");
            });
            handle.join().is_err()
        });
        assert!(cloned);
        let g = lock_unpoison(&m);
        assert_eq!(*g, 42);
    }

    #[test]
    fn zero_duration_sleep_returns_immediately() {
        let stop = AtomicBool::new(false);
        sleep_interruptible(Duration::ZERO, &stop);
    }

    #[test]
    fn already_stopped_returns_immediately() {
        let stop = AtomicBool::new(true);
        sleep_interruptible(Duration::from_secs(10), &stop);
    }

    #[test]
    fn sleeping_duration_elapses_without_excess() {
        let stop = AtomicBool::new(false);
        let t0 = Instant::now();
        sleep_interruptible(Duration::from_millis(80), &stop);
        let elapsed = t0.elapsed();
        assert!(elapsed >= Duration::from_millis(75));
        assert!(elapsed < Duration::from_millis(500));
    }
}
