use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use pluginchamber_inspector_protocol::{
    HostMessage, PROTOCOL_VERSION, PluginMessage, UiTreeSnapshot, decode_ndjson, encode_ndjson,
};

use crate::error::HostError;

const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
static NEXT_SOCK_SEQ: AtomicU64 = AtomicU64::new(1);

struct BufferedUnixStream {
    stream: UnixStream,
    buf: Vec<u8>,
}

impl BufferedUnixStream {
    fn new(stream: UnixStream) -> std::io::Result<Self> {
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            buf: Vec::with_capacity(4096),
        })
    }

    /// Read any immediately available bytes without blocking and pop the next complete `\n` line.
    /// Returns `Ok(Some(line))` on a complete line, `Ok(None)` if waiting for more bytes,
    /// or `Err` on EOF / I/O error / oversized line.
    fn try_read_line(&mut self) -> Result<Option<String>, String> {
        let mut tmp = [0u8; 4096];
        loop {
            if let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = self.buf.drain(..=pos).collect();
                let line = String::from_utf8(line_bytes)
                    .map_err(|e| format!("invalid UTF-8 from UI inspector client: {e}"))?;
                return Ok(Some(line));
            }
            match self.stream.read(&mut tmp) {
                Ok(0) => return Err("UI inspector client disconnected".into()),
                Ok(n) => {
                    if self.buf.len().saturating_add(n) > MAX_LINE_BYTES {
                        return Err("UI inspector message exceeded 16 MiB limit".into());
                    }
                    self.buf.extend_from_slice(&tmp[..n]);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(None),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("UI inspector read error: {e}")),
            }
        }
    }

    fn write_all_with_deadline(&mut self, data: &[u8], deadline: Instant) -> Result<(), String> {
        let mut written = 0usize;
        while written < data.len() {
            match self.stream.write(&data[written..]) {
                Ok(0) => return Err("UI inspector client closed connection on write".into()),
                Ok(n) => written += n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err("timed out writing request to UI inspector client".into());
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(format!("UI inspector write error: {e}")),
            }
        }
        Ok(())
    }
}

struct InspectorClientConn {
    plugin_id: String,
    conn: BufferedUnixStream,
}

/// Host-side Unix domain socket server for the Tier 1 UI inspector protocol.
///
/// One `InspectorServer` listens per `Session`. Instrumented plugin editors connect
/// as clients on `open_parented` and identify themselves via `Hello { parent_window_id }`,
/// enabling multi-instance isolation within a single `pluginchamber` process.
pub struct InspectorServer {
    listener: UnixListener,
    socket_path: PathBuf,
    pending: Vec<BufferedUnixStream>,
    clients: HashMap<u32, InspectorClientConn>,
    next_request_id: u64,
}

impl InspectorServer {
    /// Bind a unique per-session Unix domain socket in `/tmp` (or `temp_dir` fallback).
    pub fn bind_unique() -> Result<Self, HostError> {
        let pid = std::process::id();
        let seq = NEXT_SOCK_SEQ.fetch_add(1, Ordering::Relaxed);
        let filename = format!("pc-insp-{pid}-{seq}.sock");
        // Prefer `/tmp` so paths stay short (macOS 104-byte `sun_path` limit) and
        // sandbox-compatible across macOS and Linux.
        let tmp_dir = Path::new("/tmp");
        let socket_path = if tmp_dir.is_dir() {
            tmp_dir.join(&filename)
        } else {
            std::env::temp_dir().join(&filename)
        };
        Self::bind_at(socket_path)
    }

    /// Bind the inspector server at an explicit Unix socket path.
    pub fn bind_at(socket_path: PathBuf) -> Result<Self, HostError> {
        if socket_path.exists() {
            let _ = std::fs::remove_file(&socket_path);
        }
        let listener = UnixListener::bind(&socket_path).map_err(|e| {
            HostError::InspectorError(format!(
                "failed to bind UI inspector socket {}: {e}",
                socket_path.display()
            ))
        })?;
        listener.set_nonblocking(true).map_err(|e| {
            HostError::InspectorError(format!("failed to set inspector socket non-blocking: {e}"))
        })?;
        Ok(Self {
            listener,
            socket_path,
            pending: Vec::new(),
            clients: HashMap::new(),
            next_request_id: 1,
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Accept any newly connected clients and process pending `Hello` handshakes.
    pub fn poll_accept(&mut self) {
        loop {
            match self.listener.accept() {
                Ok((stream, _addr)) => {
                    if let Ok(buf_stream) = BufferedUnixStream::new(stream) {
                        self.pending.push(buf_stream);
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }

        let mut still_pending = Vec::new();
        for mut pending in self.pending.drain(..) {
            match pending.try_read_line() {
                Ok(Some(line)) => match decode_ndjson::<PluginMessage>(&line) {
                    Ok(PluginMessage::Hello {
                        protocol_version,
                        parent_window_id,
                        plugin_id,
                    }) if protocol_version == PROTOCOL_VERSION => {
                        self.clients.insert(
                            parent_window_id,
                            InspectorClientConn {
                                plugin_id,
                                conn: pending,
                            },
                        );
                    }
                    _ => {
                        // Drop unrecognized or version-mismatched handshake.
                    }
                },
                Ok(None) => still_pending.push(pending),
                Err(_) => {
                    // Client disconnected before completing Hello.
                }
            }
        }
        self.pending = still_pending;
    }

    /// Disconnect any client associated with a closing X11 parent window.
    pub fn disconnect_window(&mut self, parent_window_id: u32) {
        self.clients.remove(&parent_window_id);
    }

    pub(crate) fn retain_windows(&mut self, mut is_open: impl FnMut(u32) -> bool) {
        self.clients.retain(|id, _| is_open(*id));
    }

    pub fn is_connected(&self, parent_window_id: u32) -> bool {
        self.clients.contains_key(&parent_window_id)
    }

    pub fn connected_plugin_id(&self, parent_window_id: u32) -> Option<&str> {
        self.clients
            .get(&parent_window_id)
            .map(|c| c.plugin_id.as_str())
    }

    /// Pull a fresh `UiTreeSnapshot` from the editor attached to `parent_window_id`.
    ///
    /// Calls `pump_fn` periodically while waiting so both main-thread (`calloop`) and
    /// background-thread (`baseview`) editors can connect and answer without deadlocking.
    pub fn dump_tree(
        &mut self,
        parent_window_id: u32,
        timeout: Duration,
        mut pump_fn: impl FnMut() -> Result<(), HostError>,
    ) -> Result<UiTreeSnapshot, HostError> {
        let deadline = Instant::now() + timeout;

        // Wait for the plugin editor to finish connecting and sending `Hello`.
        while !self.clients.contains_key(&parent_window_id) {
            self.poll_accept();
            if self.clients.contains_key(&parent_window_id) {
                break;
            }
            if Instant::now() >= deadline {
                return Err(HostError::InspectorError(format!(
                    "no Tier 1 UI inspector connected for X11 parent window 0x{parent_window_id:x} \
                     (ensure the plugin was built with UI inspector support and connects to {})",
                    self.socket_path.display()
                )));
            }
            pump_fn()?;
            std::thread::sleep(Duration::from_millis(5));
        }

        let request_id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1).max(1);

        let payload = encode_ndjson(&HostMessage::DumpTree { request_id }).map_err(|e| {
            HostError::InspectorError(format!("failed to encode DumpTree request: {e}"))
        })?;

        if let Some(client) = self.clients.get_mut(&parent_window_id)
            && let Err(err) = client
                .conn
                .write_all_with_deadline(payload.as_bytes(), deadline)
        {
            self.clients.remove(&parent_window_id);
            return Err(HostError::InspectorError(err));
        }

        loop {
            self.poll_accept();
            let read_res = match self.clients.get_mut(&parent_window_id) {
                Some(client) => client.conn.try_read_line(),
                None => {
                    return Err(HostError::InspectorError(
                        "UI inspector client disconnected while awaiting snapshot".into(),
                    ));
                }
            };

            match read_res {
                Ok(Some(line)) => match decode_ndjson::<PluginMessage>(&line) {
                    Ok(PluginMessage::TreeSnapshot {
                        request_id: resp_id,
                        snapshot,
                    }) if resp_id == request_id => {
                        return Ok(snapshot);
                    }
                    Ok(PluginMessage::Error {
                        request_id: resp_id,
                        message,
                    }) if resp_id == request_id => {
                        return Err(HostError::InspectorError(format!(
                            "plugin UI inspector returned error: {message}"
                        )));
                    }
                    Ok(_) => {
                        // Ignore stale responses for earlier request IDs.
                    }
                    Err(e) => {
                        return Err(HostError::InspectorError(format!(
                            "malformed JSON from UI inspector client: {e}"
                        )));
                    }
                },
                Ok(None) => {
                    if Instant::now() >= deadline {
                        return Err(HostError::InspectorError(format!(
                            "timed out waiting for UI tree snapshot from window 0x{parent_window_id:x}"
                        )));
                    }
                    pump_fn()?;
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(err) => {
                    self.clients.remove(&parent_window_id);
                    return Err(HostError::InspectorError(err));
                }
            }
        }
    }
}

impl Drop for InspectorServer {
    fn drop(&mut self) {
        self.clients.clear();
        self.pending.clear();
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pluginchamber_inspector_protocol::{Rect, UiNode};
    use std::io::{BufRead, BufReader};

    fn spawn_mock_editor_stream(
        mut stream: UnixStream,
        parent_window_id: u32,
        plugin_id: &'static str,
        node_id: &'static str,
    ) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let hello = encode_ndjson(&PluginMessage::Hello {
                protocol_version: PROTOCOL_VERSION,
                parent_window_id,
                plugin_id: plugin_id.into(),
            })
            .unwrap();
            stream.write_all(hello.as_bytes()).unwrap();
            stream.flush().unwrap();

            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                if let Ok(HostMessage::DumpTree { request_id }) = decode_ndjson(&line) {
                    let resp = encode_ndjson(&PluginMessage::TreeSnapshot {
                        request_id,
                        snapshot: UiTreeSnapshot {
                            protocol_version: PROTOCOL_VERSION,
                            plugin_id: plugin_id.into(),
                            parent_window_id,
                            scale_factor: 1.0,
                            window_size_physical: [400, 300],
                            window_size_logical: [400.0, 300.0],
                            nodes: vec![UiNode {
                                id: node_id.into(),
                                parent_id: Some("root".into()),
                                role: "button".into(),
                                param_id: None,
                                text: Some("OK".into()),
                                bounds_physical: Rect::new(10.0, 10.0, 80.0, 30.0),
                                bounds_logical: Rect::new(10.0, 10.0, 80.0, 30.0),
                                text_bounds_physical: None,
                                visible: true,
                                enabled: true,
                                opacity: 1.0,
                                lint_ignore: false,
                                z_index: 0,
                            }],
                        },
                    })
                    .unwrap();
                    stream.write_all(resp.as_bytes()).unwrap();
                    stream.flush().unwrap();
                }
                line.clear();
            }
        })
    }

    #[test]
    fn test_multi_instance_inspector_server_routing() {
        let mut server = InspectorServer::bind_unique().expect("bind inspector");
        let path = server.socket_path().to_path_buf();
        assert!(path.exists(), "bound Unix socket file should exist");

        // Use real `UnixStream::connect` when permitted by the OS environment, or fall
        // back to `UnixStream::pair()` in strict sandboxes that disallow `connect(AF_UNIX)`.
        let connect_or_pair = |srv: &mut InspectorServer| -> UnixStream {
            match UnixStream::connect(&path) {
                Ok(client) => client,
                Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                    let (a, b) = UnixStream::pair().expect("UnixStream::pair");
                    srv.pending
                        .push(BufferedUnixStream::new(a).expect("nonblocking"));
                    b
                }
                Err(e) => panic!("unexpected connect error: {e}"),
            }
        };

        let s1 = connect_or_pair(&mut server);
        let s2 = connect_or_pair(&mut server);
        let h1 = spawn_mock_editor_stream(s1, 0x1001, "plugin.a", "btn_a");
        let h2 = spawn_mock_editor_stream(s2, 0x1002, "plugin.b", "btn_b");

        let snap1 = server
            .dump_tree(0x1001, Duration::from_secs(2), || Ok(()))
            .expect("dump window 1");
        let snap2 = server
            .dump_tree(0x1002, Duration::from_secs(2), || Ok(()))
            .expect("dump window 2");

        assert_eq!(snap1.plugin_id, "plugin.a");
        assert_eq!(snap1.nodes[0].id, "btn_a");
        assert_eq!(snap2.plugin_id, "plugin.b");
        assert_eq!(snap2.nodes[0].id, "btn_b");

        server.disconnect_window(0x1001);
        server.disconnect_window(0x1002);
        drop(server);
        assert!(!path.exists(), "socket file should be removed on Drop");
        let _ = h1.join();
        let _ = h2.join();
    }
}
