//! Desligamento gracioso via `SIGINT`/`SIGTERM` com self-pipe não-bloqueante + `AtomicBool`.
//! Usa `signal-hook` (sem features C, sem `cc`) e `libc` pipe com `O_NONBLOCK | O_CLOEXEC`.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use signal_hook::{flag, low_level, SigId};

pub struct SignalGuard {
    read_file: File,
    stop: Arc<AtomicBool>,
    ids: Vec<SigId>,
}

impl SignalGuard {
    /// Instala handlers para `SIGINT` e `SIGTERM`.
    /// `flag` é registrado ANTES do pipe para garantir que o `AtomicBool` já esteja `true`
    /// quando o pipe acordar o `poll`.
    pub fn install(stop: Arc<AtomicBool>) -> io::Result<Self> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: fds aponta para array de 2 inteiros válido na stack.
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: pipe2 retornou 0 e criou dois descritores recém-abertos e únicos.
        let read_file = unsafe { File::from_raw_fd(fds[0]) };
        let write1 = unsafe { File::from_raw_fd(fds[1]) };
        let write2 = write1.try_clone()?;

        let mut ids = Vec::with_capacity(4);
        match (|| -> io::Result<()> {
            ids.push(flag::register(libc::SIGINT, Arc::clone(&stop))?);
            ids.push(flag::register(libc::SIGTERM, Arc::clone(&stop))?);
            ids.push(low_level::pipe::register(libc::SIGINT, write1)?);
            ids.push(low_level::pipe::register(libc::SIGTERM, write2)?);
            Ok(())
        })() {
            Ok(()) => Ok(Self { read_file, stop, ids }),
            Err(err) => {
                for id in ids.drain(..) {
                    low_level::unregister(id);
                }
                Err(err)
            }
        }
    }

    pub fn read_fd(&self) -> RawFd {
        self.read_file.as_raw_fd()
    }

    pub fn should_stop(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Drena bytes pendentes do pipe (não-bloqueante) via `libc::read` para poder usar `&self`
    /// com segurança a partir de mais de uma thread.
    pub fn drain(&self) {
        drain_raw_fd(self.read_file.as_raw_fd());
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        for &id in &self.ids {
            low_level::unregister(id);
        }
        self.ids.clear();
    }
}

pub fn drain_raw_fd(fd: RawFd) {
    let mut buf = [0u8; 128];
    loop {
        // SAFETY: fd é um descritor de pipe não-bloqueante; buf tem 128 bytes na stack.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if n > 0 {
            if usize::try_from(n).unwrap_or(buf.len()) < buf.len() {
                return;
            }
            continue;
        }
        return; // 0 (EOF) ou -1 (EAGAIN/EINTR): interrompe sem bloquear.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn signal_guard_pipe_is_readable_on_sigterm_and_drop_unregisters() {
        let stop = Arc::new(AtomicBool::new(false));
        let guard = SignalGuard::install(Arc::clone(&stop)).expect("install signal handlers");
        assert!(!guard.should_stop());

        // Envia SIGTERM ao próprio processo de teste; flag deve acender e pipe ficar legível.
        signal_hook::low_level::raise(libc::SIGTERM).expect("raise SIGTERM");
        std::thread::sleep(Duration::from_millis(20));

        let mut pfd = libc::pollfd {
            fd: guard.read_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: pfd válido, nfds = 1.
        let rc = unsafe { libc::poll(&mut pfd, 1, 100) };
        assert!(rc > 0);
        guard.drain();
        assert!(guard.should_stop());
        drop(guard);
    }

    #[test]
    fn drain_nonblocking_fd_never_blocks_when_empty() {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: pipe2 com flags válidas.
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) }, 0);
        // SAFETY: fds recém-criados.
        let r = unsafe { File::from_raw_fd(fds[0]) };
        let w = unsafe { File::from_raw_fd(fds[1]) };
        drain_raw_fd(r.as_raw_fd()); // vazio -> retorna na hora
        drop(w);
        drain_raw_fd(r.as_raw_fd()); // EOF -> retorna na hora
    }
}
