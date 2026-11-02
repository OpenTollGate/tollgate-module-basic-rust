//! `spilman-signer-sidecar` — the only process that holds a Spilman channel's
//! receiver secret key.
//!
//! See `src/spilman/sidecar.rs` for the protocol, the trust boundary and the key
//! custody contract. This binary is deliberately small: parse two paths, lock
//! the socket down, serve newline-delimited request/response frames, and stop on
//! EOF or a read/write timeout.
//!
//! ```text
//! spilman-signer-sidecar --socket /run/tollgate/spilman-signer.sock \
//!                        --key-file /etc/tollgate/spilman-signer.json
//! spilman-signer-sidecar --key-file <path> --print-pubkey   # identity only
//! ```

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use tollgate_module_basic_rust::spilman::sidecar::SidecarSigner;

/// A frame is bounded: the largest legitimate request is two 64-hex fields. A
/// peer that cannot authenticate must not be able to make the sidecar allocate.
const MAX_FRAME_BYTES: u64 = 8 * 1024;

/// Idle and per-I/O deadline. A hung client must not pin the single-threaded loop.
const IO_TIMEOUT: Duration = Duration::from_secs(10);

fn usage() -> &'static str {
    "usage: spilman-signer-sidecar --socket <path> --key-file <path>\n       spilman-signer-sidecar --key-file <path> --print-pubkey"
}

fn main() -> ExitCode {
    let mut socket: Option<PathBuf> = None;
    let mut key_file: Option<PathBuf> = None;
    let mut print_pubkey = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => socket = args.next().map(PathBuf::from),
            "--key-file" => key_file = args.next().map(PathBuf::from),
            "--print-pubkey" => print_pubkey = true,
            "--help" | "-h" => {
                println!("{}", usage());
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("unknown argument {other}\n{}", usage());
                return ExitCode::from(2);
            }
        }
    }

    let Some(key_file) = key_file else {
        eprintln!("missing --key-file\n{}", usage());
        return ExitCode::from(2);
    };

    let signer = match SidecarSigner::from_key_file(&key_file) {
        Ok(signer) => signer,
        Err(e) => {
            eprintln!("refusing to start: {e}");
            return ExitCode::from(1);
        }
    };

    if print_pubkey {
        println!("{}", signer.signer_pubkey_hex());
        return ExitCode::SUCCESS;
    }

    let Some(socket) = socket else {
        eprintln!("missing --socket\n{}", usage());
        return ExitCode::from(2);
    };

    match serve(&socket, signer) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("sidecar failed: {e}");
            ExitCode::from(1)
        }
    }
}

fn serve(socket_path: &Path, mut signer: SidecarSigner) -> std::io::Result<()> {
    prepare_socket_path(socket_path)?;
    let listener = UnixListener::bind(socket_path)?;
    std::fs::set_permissions(
        socket_path,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )?;
    eprintln!(
        "spilman-signer-sidecar listening on {} for {}",
        socket_path.display(),
        signer.signer_pubkey_hex()
    );

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                if let Err(e) = handle_connection(stream, &mut signer) {
                    eprintln!("connection error: {e}");
                }
            }
            Err(e) => eprintln!("accept error: {e}"),
        }
    }
    Ok(())
}

/// Refuse to bind over a path we did not create, and unlink a stale socket.
///
/// A symlink here would let another uid redirect the socket into a directory it
/// controls, so any non-socket entry is a hard refusal rather than an unlink.
fn prepare_socket_path(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::FileTypeExt;
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => std::fs::remove_file(path),
        Ok(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!(
                    "{} exists and is not a socket; refusing to replace it",
                    path.display()
                ),
            ))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    Ok(())
}

fn handle_connection(stream: UnixStream, signer: &mut SidecarSigner) -> std::io::Result<()> {
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    // Per-connection authentication state: a session on one accepted socket
    // never vouches for another, even though the key is shared.
    let mut authed = false;
    let mut line = String::new();

    loop {
        line.clear();
        let mut limited = (&mut reader).take(MAX_FRAME_BYTES + 1);
        let read = limited.read_line(&mut line)?;
        if read == 0 {
            return Ok(());
        }
        if read as u64 > MAX_FRAME_BYTES {
            eprintln!("oversized frame refused on a connection");
            return Ok(());
        }
        if line.trim().is_empty() {
            continue;
        }
        match signer.handle_line(&line, &mut authed) {
            Ok(response) => {
                writer.write_all(response.as_bytes())?;
                writer.write_all(b"\n")?;
                writer.flush()?;
            }
            Err(e) => {
                // Transport-level failure (a poisoned signer, not a protocol
                // refusal). Close the connection; the client sees EOF and must
                // treat it as "no signature", never as success.
                eprintln!("request refused at the transport layer: {e}");
                return Ok(());
            }
        }
    }
}
