use std::fs::{self, DirBuilder, Permissions};
use std::io::{BufRead, BufReader, BufWriter, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::thread;

use crate::core::{self, SocketKind};
use crate::protocol::{ErrorBody, MAX_REQUEST_BYTES, Response};
use crate::store::CalendarStore;

fn bind_socket(path: &Path) -> Result<UnixListener, ErrorBody> {
    if let Err(e) = fs::remove_file(path)
        && e.kind() != ErrorKind::NotFound
    {
        return Err(ErrorBody::new(
            "daemon_unavailable",
            format!("failed to remove stale socket {}: {e}", path.display()),
        ));
    }

    let listener = UnixListener::bind(path).map_err(|e| {
        ErrorBody::new(
            "daemon_unavailable",
            format!("failed to bind socket {}: {e}", path.display()),
        )
    })?;

    fs::set_permissions(path, Permissions::from_mode(0o600)).map_err(|e| {
        ErrorBody::new(
            "daemon_unavailable",
            format!("failed to chmod socket {}: {e}", path.display()),
        )
    })?;

    Ok(listener)
}

fn write_response(writer: &mut BufWriter<UnixStream>, response: &Response) -> std::io::Result<()> {
    let mut line = serde_json::to_string(response).expect("Response serialization cannot fail");
    line.push('\n');
    writer.write_all(line.as_bytes())?;
    writer.flush()
}

fn handle_connection(stream: UnixStream, store: &dyn CalendarStore, socket: SocketKind) {
    let Ok(read_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_stream);
    let mut writer = BufWriter::new(stream);
    let mut buf = Vec::new();
    let max_read = (MAX_REQUEST_BYTES + 1) as u64;

    loop {
        buf.clear();
        let bytes_read = match reader.by_ref().take(max_read).read_until(b'\n', &mut buf) {
            Ok(n) => n,
            Err(_) => break,
        };

        if bytes_read == 0 {
            break;
        }

        if buf.ends_with(b"\n") {
            buf.pop();
            if buf.ends_with(b"\r") {
                buf.pop();
            }
            let response = core::handle(&buf, store, socket);
            if write_response(&mut writer, &response).is_err() {
                break;
            }
        } else if buf.len() > MAX_REQUEST_BYTES {
            let response = Response::err(
                "",
                "invalid_input",
                format!("request exceeds maximum size of {MAX_REQUEST_BYTES} bytes"),
            );
            let _ = write_response(&mut writer, &response);
            let _ = writer.get_ref().shutdown(Shutdown::Write);
            break;
        } else {
            if buf.ends_with(b"\r") {
                buf.pop();
            }
            let response = core::handle(&buf, store, socket);
            let _ = write_response(&mut writer, &response);
            break;
        }
    }
}

fn accept_loop(listener: UnixListener, store: Arc<dyn CalendarStore>, socket: SocketKind) {
    for incoming in listener.incoming() {
        let Ok(stream) = incoming else {
            continue;
        };
        let store = Arc::clone(&store);
        let _ = thread::Builder::new().spawn(move || {
            handle_connection(stream, store.as_ref(), socket);
        });
    }
}

pub fn serve(socket_dir: &Path, store: Arc<dyn CalendarStore>) -> Result<(), ErrorBody> {
    if !socket_dir.exists() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(socket_dir)
            .map_err(|e| {
                ErrorBody::new(
                    "daemon_unavailable",
                    format!(
                        "failed to create socket directory {}: {e}",
                        socket_dir.display()
                    ),
                )
            })?;
    }

    // Bind and chmod both sockets before accepting any connection so readiness on
    // read.sock guarantees write.sock is also ready with mode 0600.
    let read_listener = bind_socket(&socket_dir.join("read.sock"))?;
    let write_listener = bind_socket(&socket_dir.join("write.sock"))?;

    let write_store = Arc::clone(&store);
    let write_thread = thread::Builder::new()
        .name("calctl-write-accept".to_string())
        .spawn(move || accept_loop(write_listener, write_store, SocketKind::Write))
        .map_err(|e| {
            ErrorBody::new(
                "daemon_unavailable",
                format!("failed to start write socket accept thread: {e}"),
            )
        })?;

    accept_loop(read_listener, store, SocketKind::Read);
    let _ = write_thread.join();
    Ok(())
}
