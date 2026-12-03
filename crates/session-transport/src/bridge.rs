//! The SSH bridge (spec 4.2 item 3): `<BINARY_NAME> sessiond --stdio` on the
//! remote host execs the session executable's `stdio` subcommand, which
//! connects to this user's daemon (autostarting it), writes the 64-byte
//! preamble, then splices standard input to the socket and the socket to
//! standard output until either side closes. It parses nothing else, so
//! client and daemon negotiate versions end to end.

use std::io::{self, Read, Write};
use std::process::ExitCode;

use crate::local::{self, Halves};
use crate::{Autostart, Endpoint, preamble};

pub(crate) fn run(e: &Endpoint) -> ExitCode {
    let start = match std::env::current_exe() {
        Ok(session_binary) => Autostart::Spawn { session_binary },
        Err(_) => Autostart::Never,
    };
    let halves = match local::connect_halves(&e.path, &start) {
        Ok(h) => h,
        Err(err) => {
            eprintln!("cannot reach the background session service: {err}");
            return ExitCode::FAILURE;
        }
    };
    let ssh_connection = std::env::var("SSH_CONNECTION").ok();
    let stdout = io::stdout();
    match splice(
        halves,
        io::stdin(),
        stdout.lock(),
        ssh_connection.as_deref(),
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("session bridge: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Copies until end of file or an error, flushing after every chunk (the
/// peer must see each frame as soon as it arrives).
fn pump(r: &mut dyn Read, w: &mut dyn Write) -> io::Result<()> {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match r.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        w.write_all(&buf[..n])?;
        w.flush()?;
    }
}

/// Writes the preamble, then splices `input` → daemon on a thread and
/// daemon → `output` on this one. Returns when the daemon's side ends
/// (after its last bytes reached `output`) or `input` ends (the daemon
/// connection is then shut down in both directions, which also ends the
/// daemon's side here). The input thread may stay blocked in `input`; the
/// bridge process exits right after.
pub(crate) fn splice(
    h: Halves,
    input: impl Read + Send + 'static,
    mut output: impl Write,
    ssh_connection: Option<&str>,
) -> io::Result<()> {
    let Halves {
        mut reader,
        mut writer,
        shutdown,
    } = h;
    writer.write_all(&preamble::encode(ssh_connection))?;
    writer.flush()?;
    let s = shutdown.clone();
    std::thread::Builder::new()
        .name("bridge-input".into())
        .spawn(move || {
            let mut input = input;
            let _ = pump(&mut input, &mut writer);
            s.shutdown();
        })?;
    let r = pump(&mut reader, &mut output);
    shutdown.shutdown();
    r
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;

    /// A `Read` fed from a channel (the bridge's standard input).
    struct ChanReader {
        rx: std::sync::mpsc::Receiver<Vec<u8>>,
        pending: Vec<u8>,
    }

    impl Read for ChanReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.pending.is_empty() {
                match self.rx.recv() {
                    Ok(v) => self.pending = v,
                    Err(_) => return Ok(0),
                }
            }
            let n = buf.len().min(self.pending.len());
            buf[..n].copy_from_slice(&self.pending[..n]);
            self.pending.drain(..n);
            Ok(n)
        }
    }

    /// A shared `Write` (the bridge's standard output).
    #[derive(Clone, Default)]
    struct Sink(Arc<std::sync::Mutex<Vec<u8>>>);

    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn bridge() -> (
        UnixStream,
        std::sync::mpsc::Sender<Vec<u8>>,
        Sink,
        std::thread::JoinHandle<io::Result<()>>,
    ) {
        let (ours, daemon) = UnixStream::pair().unwrap();
        daemon
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let sink = Sink::default();
        let out = sink.clone();
        let h = local::halves(ours).unwrap();
        let t = std::thread::spawn(move || {
            splice(
                h,
                ChanReader {
                    rx,
                    pending: Vec::new(),
                },
                out,
                Some("192.0.2.7 50022 198.51.100.1 22"),
            )
        });
        (daemon, tx, sink, t)
    }

    /// Golden preamble first, then bytes both ways unchanged (garbage
    /// included: the bridge parses nothing).
    #[test]
    fn splices_after_the_golden_preamble() {
        let (mut daemon, tx, sink, t) = bridge();
        let mut pre = [0u8; preamble::PREAMBLE_LEN];
        daemon.read_exact(&mut pre).unwrap();
        let mut golden = [0u8; 64];
        golden[..8].copy_from_slice(b"CRBTBRG\0");
        golden[8..11].copy_from_slice(&[1, 1, 9]);
        golden[11..20].copy_from_slice(b"192.0.2.7");
        assert_eq!(pre, golden);
        assert_eq!(preamble::parse(&pre).unwrap().addr, "192.0.2.7");

        let garbage: Vec<u8> = (0..=255u8).cycle().take(200_000).collect();
        tx.send(garbage.clone()).unwrap();
        let mut got = vec![0u8; garbage.len()];
        daemon.read_exact(&mut got).unwrap();
        assert_eq!(got, garbage);

        daemon
            .write_all(b"\x00\xffCRBTBRG\0 from the daemon")
            .unwrap();
        // The daemon closes: the bridge returns after the last bytes.
        daemon.shutdown(std::net::Shutdown::Both).unwrap();
        t.join().unwrap().unwrap();
        assert_eq!(
            &*sink.0.lock().unwrap(),
            b"\x00\xffCRBTBRG\0 from the daemon"
        );
        drop(tx);
    }

    /// The client side closing (standard input at end of file) ends the
    /// daemon connection too.
    #[test]
    fn input_end_closes_the_daemon_side() {
        let (mut daemon, tx, _sink, t) = bridge();
        let mut pre = [0u8; preamble::PREAMBLE_LEN];
        daemon.read_exact(&mut pre).unwrap();
        tx.send(b"last".to_vec()).unwrap();
        drop(tx);
        let mut rest = Vec::new();
        daemon.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"last");
        t.join().unwrap().unwrap();
    }

    /// Without `SSH_CONNECTION` the preamble carries an empty address.
    #[test]
    fn preamble_without_an_address() {
        let (ours, mut daemon) = UnixStream::pair().unwrap();
        let h = local::halves(ours).unwrap();
        let t = std::thread::spawn(move || splice(h, io::empty(), io::sink(), None));
        let mut pre = [0u8; preamble::PREAMBLE_LEN];
        daemon.read_exact(&mut pre).unwrap();
        assert_eq!(preamble::parse(&pre).unwrap().addr, "");
        t.join().unwrap().unwrap();
    }
}
