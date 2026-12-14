//! Serialized file clipboard requests for Windows and macOS. A slow
//! provider cannot stall the foreground or fill an unbounded queue.
use crate::platform_shell::{self, ClipboardFileOperation};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, mpsc};

static SEQUENCE: AtomicU64 = AtomicU64::new(0);
type Job = Box<dyn FnOnce() + Send>;

pub struct Request {
    sequence: u64,
    sender: mpsc::SyncSender<Job>,
}

pub fn reserve_file_clipboard() -> Result<Request, String> {
    static WORKER: OnceLock<Result<mpsc::SyncSender<Job>, String>> = OnceLock::new();
    let sender = WORKER.get_or_init(|| {
        let (sender, receiver) = mpsc::sync_channel::<Job>(8);
        std::thread::Builder::new()
            .name("file-clipboard".into())
            .spawn(move || {
                for job in receiver {
                    job();
                }
            })
            .map_err(|e| e.to_string())?;
        Ok(sender)
    });
    Ok(Request {
        sequence: SEQUENCE.fetch_add(1, Ordering::Relaxed) + 1,
        sender: sender.as_ref().map_err(Clone::clone)?.clone(),
    })
}

pub fn accept_file_clipboard_result(sequence: u64) -> bool {
    SEQUENCE.load(Ordering::Relaxed) == sequence
}

impl Request {
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    fn submit<T: Send + 'static>(
        self,
        work: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) -> Result<impl std::future::Future<Output = Result<T, String>>, String> {
        let (sender, receiver) = async_channel::bounded(1);
        self.sender
            .try_send(Box::new(move || {
                let _ = sender.send_blocking(work());
            }))
            .map_err(|e| e.to_string())?;
        Ok(async move { receiver.recv().await.map_err(|e| e.to_string())? })
    }

    pub fn begin_write(
        self,
        items: Vec<(PathBuf, bool)>,
        operation: ClipboardFileOperation,
    ) -> Result<impl std::future::Future<Output = Result<(), String>>, String> {
        self.submit(move || write_files(&items, operation))
    }

    pub fn begin_read(
        self,
    ) -> Result<
        impl std::future::Future<Output = Result<(Vec<PathBuf>, ClipboardFileOperation), String>>,
        String,
    > {
        self.submit(read_files)
    }
}

#[cfg(windows)]
fn write_files(items: &[(PathBuf, bool)], op: ClipboardFileOperation) -> Result<(), String> {
    let refs: Vec<_> = items.iter().map(|(p, d)| (p.as_path(), *d)).collect();
    let ok = match op {
        ClipboardFileOperation::Copy => platform_shell::clipboard_copy_file_urls(&refs),
        ClipboardFileOperation::Move => platform_shell::clipboard_cut_file_urls(&refs),
    };
    ok.then_some(())
        .ok_or_else(|| "Clipboard unavailable".into())
}

#[cfg(windows)]
fn read_files() -> Result<(Vec<PathBuf>, ClipboardFileOperation), String> {
    Ok(platform_shell::clipboard_read_file_urls_with_operation())
}

// NSPasteboard stays on an AppKit main thread in a short-lived helper.
// Paths travel over private pipes, never via arguments or temporary files.
#[cfg(target_os = "macos")]
use std::{
    io::{Read, Write},
    os::unix::ffi::OsStrExt,
    process::{Command, Stdio},
};

#[cfg(target_os = "macos")]
fn helper() -> Result<Command, String> {
    ferail_core::path_guard::assert_off_ui_thread("file_clipboard");
    let mut cmd = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
    cmd.arg("--file-clipboard-helper");
    Ok(cmd)
}

#[cfg(target_os = "macos")]
#[allow(clippy::disallowed_methods)] // Dedicated clipboard worker, never the UI.
fn write_files(items: &[(PathBuf, bool)], _op: ClipboardFileOperation) -> Result<(), String> {
    let mut child = helper()?
        .arg("write")
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let result = (|| -> std::io::Result<()> {
        let mut pipe = std::io::BufWriter::new(child.stdin.take().unwrap());
        for (path, dir) in items {
            pipe.write_all(&[if *dir { b'd' } else { b'f' }])?;
            pipe.write_all(path.as_os_str().as_bytes())?;
            pipe.write_all(&[0])?;
        }
        pipe.write_all(&[0])?;
        pipe.flush()
    })();
    let status = child.wait().map_err(|e| e.to_string())?;
    result.map_err(|e| e.to_string())?;
    status
        .success()
        .then_some(())
        .ok_or_else(|| "Clipboard unavailable".into())
}

#[cfg(target_os = "macos")]
#[allow(clippy::disallowed_methods)] // Dedicated clipboard worker.
fn read_files() -> Result<(Vec<PathBuf>, ClipboardFileOperation), String> {
    let reply = helper()?.arg("read").output().map_err(|e| e.to_string())?;
    if !reply.status.success() {
        return Err("Clipboard unavailable".into());
    }
    let paths = reply
        .stdout
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| PathBuf::from(std::ffi::OsStr::from_bytes(p)))
        .collect();
    Ok((paths, ClipboardFileOperation::Copy))
}

#[cfg(target_os = "macos")]
pub fn run_helper() -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    match std::env::args_os()
        .nth(2)
        .and_then(|s| s.into_string().ok())
        .as_deref()
    {
        Some("read") => {
            let paths = platform_shell::clipboard_read_file_urls();
            let mut out = std::io::BufWriter::new(std::io::stdout().lock());
            for path in paths {
                out.write_all(path.as_os_str().as_bytes())?;
                out.write_all(&[0])?;
            }
            out.flush()
        }
        Some("write") => {
            let mut buf = Vec::new();
            std::io::stdin()
                .take(32 * 1024 * 1024 + 1)
                .read_to_end(&mut buf)?;
            if buf.len() > 32 * 1024 * 1024 || !buf.ends_with(&[0, 0]) {
                return Err(ErrorKind::InvalidData.into());
            }
            let mut refs = Vec::new();
            for record in buf[..buf.len() - 2].split(|b| *b == 0) {
                if record.len() < 2 || refs.len() >= 20000 {
                    return Err(ErrorKind::InvalidData.into());
                }
                let path = std::path::Path::new(std::ffi::OsStr::from_bytes(&record[1..]));
                refs.push((path, record[0] == b'd'));
            }
            platform_shell::clipboard_copy_file_urls(&refs)
                .then_some(())
                .ok_or_else(|| Error::other("Clipboard unavailable"))
        }
        _ => Err(ErrorKind::InvalidInput.into()),
    }
}
