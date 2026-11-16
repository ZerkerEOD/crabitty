//! The deny-all WASI 0.2 shim (spec 6.2).
//!
//! Components built by standard toolchains import WASI 0.2 even when they
//! never use it. The host links exactly this:
//! - `wasi:cli/environment`: no variables, no arguments, no working
//!   directory;
//! - `wasi:cli/exit`: ends the instance (a trap, reported as such);
//! - `wasi:cli/stdin`: an empty stream; `stdout`/`stderr`: lines into the
//!   plugin's log (rate-limited); no terminals;
//! - `wasi:clocks`: the real monotonic and wall clocks; waiting is bounded
//!   by the call's deadline;
//! - `wasi:random`: the operating system's random source;
//! - `wasi:filesystem`: no preopened directory, so no descriptor can ever
//!   exist; every descriptor method fails with `bad-descriptor`;
//! - `wasi:sockets`, `wasi:http`: **not linked**. A component importing
//!   them fails to instantiate.

use std::time::{Duration, Instant, SystemTime};

use wasmtime::component::Resource;

use crate::bindings::wasi::wasi::cli::{
    environment, exit, stderr, stdin, stdout, terminal_input, terminal_output, terminal_stderr,
    terminal_stdin, terminal_stdout,
};
use crate::bindings::wasi::wasi::clocks::{monotonic_clock, wall_clock};
use crate::bindings::wasi::wasi::filesystem::{preopens, types as fs};
use crate::bindings::wasi::wasi::io::{error as ioerror, poll, streams};
use crate::bindings::wasi::wasi::random::{insecure, insecure_seed, random};
use crate::ctx::PluginCtx;
use crate::pluginlog::Stream;

/// An output stream: the plugin's stdout or stderr.
#[derive(Debug)]
pub enum OutputStream {
    /// Standard output.
    Stdout,
    /// Standard error.
    Stderr,
}

/// An input stream: stdin, always at its end.
#[derive(Debug)]
pub struct InputStream;

/// Something to wait for.
#[derive(Debug)]
pub enum Pollable {
    /// Ready now (streams are always ready).
    Ready,
    /// Ready at this time.
    At(Instant),
}

/// A stream error's detail.
#[derive(Debug)]
pub struct IoError(pub String);

/// A filesystem descriptor. None is ever created (no preopens).
#[derive(Debug)]
pub struct Descriptor(());

/// A directory listing. None is ever created.
#[derive(Debug)]
pub struct DirectoryEntryStream(());

/// A terminal. None is ever created.
#[derive(Debug)]
pub struct TerminalInput(());

/// A terminal. None is ever created.
#[derive(Debug)]
pub struct TerminalOutput(());

/// The plugin called `wasi:cli/exit`.
#[derive(Debug)]
pub struct ExitCalled(pub bool);

impl std::fmt::Display for ExitCalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the plugin called exit ({})",
            if self.0 { "success" } else { "failure" }
        )
    }
}

impl std::error::Error for ExitCalled {}

/// Most bytes accepted by one write.
const WRITE_BUDGET: u64 = 64 << 10;
/// Largest random buffer per call.
const MAX_RANDOM: u64 = 1 << 20;

fn trap(msg: &str) -> wasmtime::Error {
    wasmtime::format_err!("{msg}")
}

impl environment::Host for PluginCtx {
    fn get_environment(&mut self) -> wasmtime::Result<Vec<(String, String)>> {
        Ok(Vec::new())
    }
    fn get_arguments(&mut self) -> wasmtime::Result<Vec<String>> {
        Ok(Vec::new())
    }
    fn initial_cwd(&mut self) -> wasmtime::Result<Option<String>> {
        Ok(None)
    }
}

impl exit::Host for PluginCtx {
    fn exit(&mut self, status: Result<(), ()>) -> wasmtime::Result<()> {
        Err(wasmtime::Error::new(ExitCalled(status.is_ok())))
    }
    fn exit_with_code(&mut self, status_code: u8) -> wasmtime::Result<()> {
        Err(wasmtime::Error::new(ExitCalled(status_code == 0)))
    }
}

impl stdin::Host for PluginCtx {
    fn get_stdin(&mut self) -> wasmtime::Result<Resource<InputStream>> {
        Ok(self.table.push(InputStream)?)
    }
}

impl stdout::Host for PluginCtx {
    fn get_stdout(&mut self) -> wasmtime::Result<Resource<OutputStream>> {
        Ok(self.table.push(OutputStream::Stdout)?)
    }
}

impl stderr::Host for PluginCtx {
    fn get_stderr(&mut self) -> wasmtime::Result<Resource<OutputStream>> {
        Ok(self.table.push(OutputStream::Stderr)?)
    }
}

impl terminal_input::HostTerminalInput for PluginCtx {
    fn drop(&mut self, rep: Resource<TerminalInput>) -> wasmtime::Result<()> {
        self.table.delete(rep)?;
        Ok(())
    }
}
impl terminal_input::Host for PluginCtx {}

impl terminal_output::HostTerminalOutput for PluginCtx {
    fn drop(&mut self, rep: Resource<TerminalOutput>) -> wasmtime::Result<()> {
        self.table.delete(rep)?;
        Ok(())
    }
}
impl terminal_output::Host for PluginCtx {}

impl terminal_stdin::Host for PluginCtx {
    fn get_terminal_stdin(&mut self) -> wasmtime::Result<Option<Resource<TerminalInput>>> {
        Ok(None)
    }
}
impl terminal_stdout::Host for PluginCtx {
    fn get_terminal_stdout(&mut self) -> wasmtime::Result<Option<Resource<TerminalOutput>>> {
        Ok(None)
    }
}
impl terminal_stderr::Host for PluginCtx {
    fn get_terminal_stderr(&mut self) -> wasmtime::Result<Option<Resource<TerminalOutput>>> {
        Ok(None)
    }
}

impl monotonic_clock::Host for PluginCtx {
    fn now(&mut self) -> wasmtime::Result<u64> {
        Ok(self.clock_base.elapsed().as_nanos() as u64)
    }
    fn resolution(&mut self) -> wasmtime::Result<u64> {
        Ok(1)
    }
    fn subscribe_instant(&mut self, when: u64) -> wasmtime::Result<Resource<Pollable>> {
        let at = self.clock_base + Duration::from_nanos(when);
        Ok(self.table.push(Pollable::At(at))?)
    }
    fn subscribe_duration(&mut self, when: u64) -> wasmtime::Result<Resource<Pollable>> {
        let at = Instant::now()
            .checked_add(Duration::from_nanos(when))
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(86_400));
        Ok(self.table.push(Pollable::At(at))?)
    }
}

impl wall_clock::Host for PluginCtx {
    fn now(&mut self) -> wasmtime::Result<wall_clock::Datetime> {
        let d = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        Ok(wall_clock::Datetime {
            seconds: d.as_secs(),
            nanoseconds: d.subsec_nanos(),
        })
    }
    fn resolution(&mut self) -> wasmtime::Result<wall_clock::Datetime> {
        Ok(wall_clock::Datetime {
            seconds: 0,
            nanoseconds: 1000,
        })
    }
}

fn os_random(len: u64) -> wasmtime::Result<Vec<u8>> {
    if len > MAX_RANDOM {
        return Err(trap("random: at most 1 MiB per call"));
    }
    let mut buf = vec![0u8; len as usize];
    getrandom::getrandom(&mut buf).map_err(|e| trap(&format!("random source failed: {e}")))?;
    Ok(buf)
}

fn os_u64() -> wasmtime::Result<u64> {
    let b = os_random(8)?;
    let mut a = [0u8; 8];
    a.copy_from_slice(&b);
    Ok(u64::from_le_bytes(a))
}

impl random::Host for PluginCtx {
    fn get_random_bytes(&mut self, len: u64) -> wasmtime::Result<Vec<u8>> {
        os_random(len)
    }
    fn get_random_u64(&mut self) -> wasmtime::Result<u64> {
        os_u64()
    }
}

impl insecure::Host for PluginCtx {
    fn get_insecure_random_bytes(&mut self, len: u64) -> wasmtime::Result<Vec<u8>> {
        os_random(len)
    }
    fn get_insecure_random_u64(&mut self) -> wasmtime::Result<u64> {
        os_u64()
    }
}

impl insecure_seed::Host for PluginCtx {
    fn insecure_seed(&mut self) -> wasmtime::Result<(u64, u64)> {
        Ok((os_u64()?, os_u64()?))
    }
}

impl ioerror::HostError for PluginCtx {
    fn to_debug_string(&mut self, self_: Resource<IoError>) -> wasmtime::Result<String> {
        Ok(self.table.get(&self_)?.0.clone())
    }
    fn drop(&mut self, rep: Resource<IoError>) -> wasmtime::Result<()> {
        self.table.delete(rep)?;
        Ok(())
    }
}
impl ioerror::Host for PluginCtx {}

impl PluginCtx {
    fn ready(&self, p: &Pollable) -> bool {
        match p {
            Pollable::Ready => true,
            Pollable::At(t) => Instant::now() >= *t,
        }
    }

    /// Sleeps until `until`, but never past the call's deadline (the epoch
    /// check traps right after, when the deadline passed).
    fn wait_until(&self, until: Instant) {
        let cap = self.call_deadline();
        let until = until.min(cap);
        let now = Instant::now();
        if until > now {
            std::thread::sleep(until - now);
        }
    }
}

impl poll::HostPollable for PluginCtx {
    fn ready(&mut self, self_: Resource<Pollable>) -> wasmtime::Result<bool> {
        let p = self.table.get(&self_)?;
        Ok(PluginCtx::ready(self, p))
    }
    fn block(&mut self, self_: Resource<Pollable>) -> wasmtime::Result<()> {
        let at = match self.table.get(&self_)? {
            Pollable::Ready => return Ok(()),
            Pollable::At(t) => *t,
        };
        self.wait_until(at);
        Ok(())
    }
    fn drop(&mut self, rep: Resource<Pollable>) -> wasmtime::Result<()> {
        self.table.delete(rep)?;
        Ok(())
    }
}

impl poll::Host for PluginCtx {
    fn poll(&mut self, in_: Vec<Resource<Pollable>>) -> wasmtime::Result<Vec<u32>> {
        if in_.is_empty() {
            return Err(trap("poll: empty list"));
        }
        let mut earliest: Option<Instant> = None;
        for r in &in_ {
            match self.table.get(r)? {
                Pollable::Ready => earliest = Some(Instant::now()),
                Pollable::At(t) => earliest = Some(earliest.map_or(*t, |e| e.min(*t))),
            }
        }
        if let Some(t) = earliest {
            self.wait_until(t);
        }
        let mut out = Vec::new();
        for (i, r) in in_.iter().enumerate() {
            if PluginCtx::ready(self, self.table.get(r)?) {
                out.push(i as u32);
            }
        }
        Ok(out)
    }
}

impl streams::HostInputStream for PluginCtx {
    fn read(
        &mut self,
        _: Resource<InputStream>,
        _: u64,
    ) -> wasmtime::Result<Result<Vec<u8>, streams::StreamError>> {
        Ok(Err(streams::StreamError::Closed))
    }
    fn blocking_read(
        &mut self,
        _: Resource<InputStream>,
        _: u64,
    ) -> wasmtime::Result<Result<Vec<u8>, streams::StreamError>> {
        Ok(Err(streams::StreamError::Closed))
    }
    fn skip(
        &mut self,
        _: Resource<InputStream>,
        _: u64,
    ) -> wasmtime::Result<Result<u64, streams::StreamError>> {
        Ok(Err(streams::StreamError::Closed))
    }
    fn blocking_skip(
        &mut self,
        _: Resource<InputStream>,
        _: u64,
    ) -> wasmtime::Result<Result<u64, streams::StreamError>> {
        Ok(Err(streams::StreamError::Closed))
    }
    fn subscribe(&mut self, _: Resource<InputStream>) -> wasmtime::Result<Resource<Pollable>> {
        Ok(self.table.push(Pollable::Ready)?)
    }
    fn drop(&mut self, rep: Resource<InputStream>) -> wasmtime::Result<()> {
        self.table.delete(rep)?;
        Ok(())
    }
}

impl PluginCtx {
    fn out(&mut self, s: &Resource<OutputStream>, bytes: &[u8]) -> wasmtime::Result<()> {
        let which = match self.table.get(s)? {
            OutputStream::Stdout => Stream::Out,
            OutputStream::Stderr => Stream::Err,
        };
        self.shared.log.stream(which, bytes);
        Ok(())
    }
}

type StreamResult<T> = wasmtime::Result<Result<T, streams::StreamError>>;

impl streams::HostOutputStream for PluginCtx {
    fn check_write(&mut self, _: Resource<OutputStream>) -> StreamResult<u64> {
        Ok(Ok(WRITE_BUDGET))
    }
    fn write(&mut self, s: Resource<OutputStream>, contents: Vec<u8>) -> StreamResult<()> {
        if contents.len() as u64 > WRITE_BUDGET {
            return Err(trap("write over the permitted size"));
        }
        self.out(&s, &contents)?;
        Ok(Ok(()))
    }
    fn blocking_write_and_flush(
        &mut self,
        s: Resource<OutputStream>,
        contents: Vec<u8>,
    ) -> StreamResult<()> {
        self.write(s, contents)
    }
    fn flush(&mut self, _: Resource<OutputStream>) -> StreamResult<()> {
        Ok(Ok(()))
    }
    fn blocking_flush(&mut self, _: Resource<OutputStream>) -> StreamResult<()> {
        Ok(Ok(()))
    }
    fn subscribe(&mut self, _: Resource<OutputStream>) -> wasmtime::Result<Resource<Pollable>> {
        Ok(self.table.push(Pollable::Ready)?)
    }
    fn write_zeroes(&mut self, s: Resource<OutputStream>, len: u64) -> StreamResult<()> {
        if len > WRITE_BUDGET {
            return Err(trap("write over the permitted size"));
        }
        self.out(&s, &vec![0; len as usize])?;
        Ok(Ok(()))
    }
    fn blocking_write_zeroes_and_flush(
        &mut self,
        s: Resource<OutputStream>,
        len: u64,
    ) -> StreamResult<()> {
        self.write_zeroes(s, len)
    }
    fn splice(
        &mut self,
        _: Resource<OutputStream>,
        _: Resource<InputStream>,
        _: u64,
    ) -> StreamResult<u64> {
        Ok(Err(streams::StreamError::Closed))
    }
    fn blocking_splice(
        &mut self,
        _: Resource<OutputStream>,
        _: Resource<InputStream>,
        _: u64,
    ) -> StreamResult<u64> {
        Ok(Err(streams::StreamError::Closed))
    }
    fn drop(&mut self, rep: Resource<OutputStream>) -> wasmtime::Result<()> {
        self.table.delete(rep)?;
        Ok(())
    }
}
impl streams::Host for PluginCtx {}

impl preopens::Host for PluginCtx {
    fn get_directories(&mut self) -> wasmtime::Result<Vec<(Resource<Descriptor>, String)>> {
        Ok(Vec::new())
    }
}

type FsResult<T> = wasmtime::Result<Result<T, fs::ErrorCode>>;
const BAD: fs::ErrorCode = fs::ErrorCode::BadDescriptor;

impl fs::HostDescriptor for PluginCtx {
    fn read_via_stream(
        &mut self,
        _: Resource<Descriptor>,
        _: u64,
    ) -> FsResult<Resource<InputStream>> {
        Ok(Err(BAD))
    }
    fn write_via_stream(
        &mut self,
        _: Resource<Descriptor>,
        _: u64,
    ) -> FsResult<Resource<OutputStream>> {
        Ok(Err(BAD))
    }
    fn append_via_stream(&mut self, _: Resource<Descriptor>) -> FsResult<Resource<OutputStream>> {
        Ok(Err(BAD))
    }
    fn advise(&mut self, _: Resource<Descriptor>, _: u64, _: u64, _: fs::Advice) -> FsResult<()> {
        Ok(Err(BAD))
    }
    fn sync_data(&mut self, _: Resource<Descriptor>) -> FsResult<()> {
        Ok(Err(BAD))
    }
    fn get_flags(&mut self, _: Resource<Descriptor>) -> FsResult<fs::DescriptorFlags> {
        Ok(Err(BAD))
    }
    fn get_type(&mut self, _: Resource<Descriptor>) -> FsResult<fs::DescriptorType> {
        Ok(Err(BAD))
    }
    fn set_size(&mut self, _: Resource<Descriptor>, _: u64) -> FsResult<()> {
        Ok(Err(BAD))
    }
    fn set_times(
        &mut self,
        _: Resource<Descriptor>,
        _: fs::NewTimestamp,
        _: fs::NewTimestamp,
    ) -> FsResult<()> {
        Ok(Err(BAD))
    }
    fn read(&mut self, _: Resource<Descriptor>, _: u64, _: u64) -> FsResult<(Vec<u8>, bool)> {
        Ok(Err(BAD))
    }
    fn write(&mut self, _: Resource<Descriptor>, _: Vec<u8>, _: u64) -> FsResult<u64> {
        Ok(Err(BAD))
    }
    fn read_directory(
        &mut self,
        _: Resource<Descriptor>,
    ) -> FsResult<Resource<DirectoryEntryStream>> {
        Ok(Err(BAD))
    }
    fn sync(&mut self, _: Resource<Descriptor>) -> FsResult<()> {
        Ok(Err(BAD))
    }
    fn create_directory_at(&mut self, _: Resource<Descriptor>, _: String) -> FsResult<()> {
        Ok(Err(BAD))
    }
    fn stat(&mut self, _: Resource<Descriptor>) -> FsResult<fs::DescriptorStat> {
        Ok(Err(BAD))
    }
    fn stat_at(
        &mut self,
        _: Resource<Descriptor>,
        _: fs::PathFlags,
        _: String,
    ) -> FsResult<fs::DescriptorStat> {
        Ok(Err(BAD))
    }
    fn set_times_at(
        &mut self,
        _: Resource<Descriptor>,
        _: fs::PathFlags,
        _: String,
        _: fs::NewTimestamp,
        _: fs::NewTimestamp,
    ) -> FsResult<()> {
        Ok(Err(BAD))
    }
    fn link_at(
        &mut self,
        _: Resource<Descriptor>,
        _: fs::PathFlags,
        _: String,
        _: Resource<Descriptor>,
        _: String,
    ) -> FsResult<()> {
        Ok(Err(BAD))
    }
    fn open_at(
        &mut self,
        _: Resource<Descriptor>,
        _: fs::PathFlags,
        _: String,
        _: fs::OpenFlags,
        _: fs::DescriptorFlags,
    ) -> FsResult<Resource<Descriptor>> {
        Ok(Err(BAD))
    }
    fn readlink_at(&mut self, _: Resource<Descriptor>, _: String) -> FsResult<String> {
        Ok(Err(BAD))
    }
    fn remove_directory_at(&mut self, _: Resource<Descriptor>, _: String) -> FsResult<()> {
        Ok(Err(BAD))
    }
    fn rename_at(
        &mut self,
        _: Resource<Descriptor>,
        _: String,
        _: Resource<Descriptor>,
        _: String,
    ) -> FsResult<()> {
        Ok(Err(BAD))
    }
    fn symlink_at(&mut self, _: Resource<Descriptor>, _: String, _: String) -> FsResult<()> {
        Ok(Err(BAD))
    }
    fn unlink_file_at(&mut self, _: Resource<Descriptor>, _: String) -> FsResult<()> {
        Ok(Err(BAD))
    }
    fn is_same_object(
        &mut self,
        _: Resource<Descriptor>,
        _: Resource<Descriptor>,
    ) -> wasmtime::Result<bool> {
        Ok(false)
    }
    fn metadata_hash(&mut self, _: Resource<Descriptor>) -> FsResult<fs::MetadataHashValue> {
        Ok(Err(BAD))
    }
    fn metadata_hash_at(
        &mut self,
        _: Resource<Descriptor>,
        _: fs::PathFlags,
        _: String,
    ) -> FsResult<fs::MetadataHashValue> {
        Ok(Err(BAD))
    }
    fn drop(&mut self, rep: Resource<Descriptor>) -> wasmtime::Result<()> {
        self.table.delete(rep)?;
        Ok(())
    }
}

impl fs::HostDirectoryEntryStream for PluginCtx {
    fn read_directory_entry(
        &mut self,
        _: Resource<DirectoryEntryStream>,
    ) -> FsResult<Option<fs::DirectoryEntry>> {
        Ok(Err(BAD))
    }
    fn drop(&mut self, rep: Resource<DirectoryEntryStream>) -> wasmtime::Result<()> {
        self.table.delete(rep)?;
        Ok(())
    }
}

impl fs::Host for PluginCtx {
    fn filesystem_error_code(
        &mut self,
        _: Resource<IoError>,
    ) -> wasmtime::Result<Option<fs::ErrorCode>> {
        Ok(None)
    }
}

/// Adds the shim to `linker`.
pub fn add_to_linker(linker: &mut wasmtime::component::Linker<PluginCtx>) -> wasmtime::Result<()> {
    crate::bindings::wasi::Shim::add_to_linker::<PluginCtx, wasmtime::component::HasSelf<PluginCtx>>(
        linker,
        |c| c,
    )
}
