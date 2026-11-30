//! Local JSON-lines IPC client/server for live agent & CLI control of the running `detent` daemon.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;

use anyhow::{Context, Result};
use detent_core::ipc::{IpcRequest, IpcResponse};

#[cfg(unix)]
pub fn send_request(socket_path: &Path, req: &IpcRequest) -> Result<IpcResponse> {
    use std::os::unix::net::UnixStream;
    let mut stream = UnixStream::connect(socket_path).with_context(|| {
        format!(
            "could not connect to running detent daemon at {} (start it with `detent run`)",
            socket_path.display()
        )
    })?;
    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    reader.read_line(&mut resp_line)?;
    let resp: IpcResponse = serde_json::from_str(resp_line.trim())?;
    Ok(resp)
}

#[cfg(unix)]
pub fn spawn_server<F>(socket_path: std::path::PathBuf, handler: F) -> Result<()>
where
    F: Fn(IpcRequest) -> IpcResponse + Send + Sync + 'static,
{
    use std::os::unix::net::UnixListener;

    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if socket_path.exists() {
        let _ = std::fs::remove_file(&socket_path);
    }

    let listener = UnixListener::bind(&socket_path)
        .with_context(|| format!("failed to bind IPC socket at {}", socket_path.display()))?;

    std::thread::Builder::new()
        .name("detent-ipc".into())
        .spawn(move || {
            for conn in listener.incoming().flatten() {
                let mut reader = BufReader::new(&conn);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).is_ok() && !req_line.trim().is_empty() {
                    let resp = match serde_json::from_str::<IpcRequest>(req_line.trim()) {
                        Ok(req) => handler(req),
                        Err(e) => IpcResponse::Error {
                            message: format!("invalid IPC request: {e}"),
                        },
                    };
                    if let Ok(mut out) = serde_json::to_string(&resp) {
                        out.push('\n');
                        let mut writer = &conn;
                        let _ = writer.write_all(out.as_bytes());
                        let _ = writer.flush();
                    }
                }
            }
        })?;

    Ok(())
}

#[cfg(not(unix))]
const WINDOWS_IPC_ADDR: &str = "127.0.0.1:47621";

#[cfg(not(unix))]
pub fn send_request(_socket_path: &Path, req: &IpcRequest) -> Result<IpcResponse> {
    use std::net::TcpStream;
    let mut stream = TcpStream::connect(WINDOWS_IPC_ADDR)
        .context("could not connect to running detent daemon (start it with `detent run`)")?;
    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    stream.write_all(line.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    reader.read_line(&mut resp_line)?;
    Ok(serde_json::from_str(resp_line.trim())?)
}

#[cfg(not(unix))]
pub fn spawn_server<F>(_socket_path: std::path::PathBuf, handler: F) -> Result<()>
where
    F: Fn(IpcRequest) -> IpcResponse + Send + Sync + 'static,
{
    use std::net::TcpListener;
    let listener = TcpListener::bind(WINDOWS_IPC_ADDR)?;
    std::thread::Builder::new()
        .name("detent-ipc".into())
        .spawn(move || {
            for conn in listener.incoming().flatten() {
                let mut reader = BufReader::new(&conn);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).is_ok() && !req_line.trim().is_empty() {
                    let resp = match serde_json::from_str::<IpcRequest>(req_line.trim()) {
                        Ok(req) => handler(req),
                        Err(e) => IpcResponse::Error {
                            message: format!("invalid IPC request: {e}"),
                        },
                    };
                    if let Ok(mut out) = serde_json::to_string(&resp) {
                        out.push('\n');
                        let mut writer = &conn;
                        let _ = writer.write_all(out.as_bytes());
                        let _ = writer.flush();
                    }
                }
            }
        })?;
    Ok(())
}
