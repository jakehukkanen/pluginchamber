use host_core::inspector_protocol::{PROTOCOL_VERSION, PluginMessage, encode_ndjson};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use host_core::*;
use x11_driver::X11Driver;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, CreateWindowAux, WindowClass};
use x11rb::rust_connection::RustConnection;

// Use a private display so input cleanup never sends XTEST events to the desktop.
struct Display(Child);
impl Drop for Display {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Default, Clone, Copy)]
enum Close {
    #[default]
    Immediate,
    Delayed,
    Retain,
    Fail,
    FailOpenAndRetain,
}

#[derive(Default)]
struct State {
    parent: u32,
    child: u32,
    mode: Close,
    notify: bool,
    worker: Option<thread::JoinHandle<()>>,
}

#[derive(Clone)]
struct Editor {
    conn: Arc<RustConnection>,
    state: Arc<Mutex<State>>,
}

impl PluginLoader for Editor {
    fn load(&self, _: &Path, _: Option<&str>) -> Result<Box<dyn PluginBackend>, HostError> {
        Ok(Box::new(self.clone()))
    }
}

impl PluginBackend for Editor {
    fn gui_open(&mut self, parent: X11ParentHandle, _: f64) -> Result<GuiSize, HostError> {
        let mut state = self.state.lock().unwrap();
        state.parent = parent.window_id;
        state.child = self.conn.generate_id().unwrap();
        self.conn
            .create_window(
                0,
                state.child,
                state.parent,
                0,
                0,
                64,
                64,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap()
            .check()
            .unwrap();
        self.conn.map_window(state.child).unwrap().check().unwrap();
        if matches!(state.mode, Close::FailOpenAndRetain) {
            return Err(HostError::GuiError("fixture open failure".into()));
        }
        Ok(GuiSize {
            width: 64,
            height: 64,
        })
    }

    fn poll_main_thread(&mut self) -> Vec<LoopCommand> {
        if std::mem::take(&mut self.state.lock().unwrap().notify) {
            vec![LoopCommand::GuiClosed]
        } else {
            vec![]
        }
    }

    fn gui_close(&mut self) -> Result<(), HostError> {
        let mut state = self.state.lock().unwrap();
        let child = state.child;
        match state.mode {
            Close::Immediate => self.conn.destroy_window(child).unwrap().check().unwrap(),
            Close::Delayed => {
                let conn = self.conn.clone();
                state.worker = Some(thread::spawn(move || {
                    // ConfigureNotify traffic must not end the wait. Checked drawing fails
                    // if the host destroys the parent during the final frames.
                    for x in 1..=8 {
                        thread::sleep(Duration::from_millis(10));
                        conn.configure_window(
                            child,
                            &x11rb::protocol::xproto::ConfigureWindowAux::new().x(x),
                        )
                        .unwrap()
                        .check()
                        .unwrap();
                        conn.clear_area(false, child, 0, 0, 1, 1)
                            .unwrap()
                            .check()
                            .unwrap();
                    }
                    conn.destroy_window(child).unwrap().check().unwrap();
                }));
            }
            Close::Retain => (),
            Close::FailOpenAndRetain => {
                return Err(HostError::GuiError("fixture cleanup failure".into()));
            }
            Close::Fail => {
                self.conn.destroy_window(child).unwrap().check().unwrap();
                return Err(HostError::GuiError("fixture close failure".into()));
            }
        }
        Ok(())
    }

    fn descriptor(&self) -> PluginDescriptor {
        PluginDescriptor {
            id: "fixture".into(),
            name: "fixture".into(),
            format: PluginFormat::Mock,
            vendor: String::new(),
            version: String::new(),
            description: String::new(),
            features: vec![],
        }
    }
    fn activate(&mut self, _: AudioConfig) -> Result<(), HostError> {
        Ok(())
    }
    fn deactivate(&mut self) -> Result<(), HostError> {
        Ok(())
    }
    fn is_active(&self) -> bool {
        true
    }
    fn list_params(&self) -> Vec<ParamInfo> {
        vec![]
    }
    fn get_param_value(&mut self, _: &str) -> Result<f64, HostError> {
        unreachable!()
    }
    fn set_param_value(&mut self, _: &str, _: f64) -> Result<(), HostError> {
        unreachable!()
    }
    fn format_param_value(&mut self, _: &str, _: f64) -> Result<String, HostError> {
        unreachable!()
    }
    fn parse_param_text(&mut self, _: &str, _: &str) -> Result<f64, HostError> {
        unreachable!()
    }
    fn process_block(
        &mut self,
        _: &[&[f32]],
        _: &mut [&mut [f32]],
        _: &[HostEvent],
        _: TransportState,
    ) -> Result<(), HostError> {
        unreachable!()
    }
    fn save_state(&mut self) -> Result<Vec<u8>, HostError> {
        unreachable!()
    }
    fn load_state(&mut self, _: &[u8]) -> Result<(), HostError> {
        unreachable!()
    }
    fn gui_resize(&mut self, _: u32, _: u32) -> Result<GuiSize, HostError> {
        unreachable!()
    }
}

#[test]
fn editor_teardown() {
    let xvfb = Command::new("Xvfb")
        .args([
            "-displayfd",
            "1",
            "-screen",
            "0",
            "3840x2160x24",
            "-ac",
            "+extension",
            "GLX",
            "+extension",
            "XTEST",
            "+render",
            "-noreset",
        ])
        .stdout(Stdio::piped())
        .spawn();
    let mut server = match xvfb {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        other => Display(other.unwrap()),
    };
    let mut number = String::new();
    BufReader::new(server.0.stdout.take().unwrap())
        .read_line(&mut number)
        .unwrap();
    assert!(!number.trim().is_empty());
    let display = format!(":{}", number.trim());
    let driver = X11Driver::connect(Some(&display)).unwrap();
    let conn = Arc::new(RustConnection::connect(Some(&display)).unwrap().0);
    let state = Arc::new(Mutex::new(State::default()));
    let editor = Editor {
        conn: conn.clone(),
        state: state.clone(),
    };
    let mut session = Session::new(Box::new(editor), Some(Box::new(driver)));
    let load = |session: &mut Session| {
        session
            .load_plugin(Path::new("fixture"), Some("editor".into()), None)
            .unwrap();
    };
    let open = |session: &mut Session, mode| {
        state.lock().unwrap().mode = mode;
        session.open_gui(None, 1.0).unwrap();
        Instant::now()
    };
    let check = |start: Instant| {
        let mut s = state.lock().unwrap();
        if matches!(s.mode, Close::Delayed) {
            s.worker.take().unwrap().join().unwrap();
        }
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(conn.query_tree(s.parent).unwrap().reply().is_err());
    };

    load(&mut session);
    let start = open(&mut session, Close::Immediate);
    session.close_gui(None).unwrap();
    assert!(start.elapsed() < Duration::from_millis(250));
    check(start);

    let start = open(&mut session, Close::Delayed);
    session.close_gui(None).unwrap();
    check(start);

    let start = open(&mut session, Close::Delayed);
    let mut client = UnixStream::connect(session.inspector_socket_path().unwrap()).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let hello = encode_ndjson(&PluginMessage::Hello {
        protocol_version: PROTOCOL_VERSION,
        parent_window_id: state.lock().unwrap().parent,
        plugin_id: "fixture".into(),
    })
    .unwrap();
    client.write_all(hello.as_bytes()).unwrap();
    state.lock().unwrap().notify = true;
    assert!(
        matches!(session.ui_dump(None, None, 0, 10), Err(HostError::GuiError(e)) if e.contains("closed during inspection"))
    );
    let mut request = String::new();
    client.read_to_string(&mut request).unwrap(); // EOF proves the inspector disconnected.
    assert!(!request.is_empty());
    assert!(session.window_size(None).is_err());
    check(start);
    assert!(session.take_teardown_warnings().is_empty());

    let start = open(&mut session, Close::Retain);
    let report = session.run_scenario(&Scenario {
        name: "timeout".into(),
        description: String::new(),
        steps: vec![ScenarioStep::CloseGui { instance_id: None }],
    });
    assert!(report.passed);
    assert!(
        report.outcomes[0]
            .detail
            .contains("editor child detachment timed out")
    );
    assert!(start.elapsed() >= Duration::from_millis(500));
    check(start);

    // A partial open can both fail cleanup and leave a child attached.
    state.lock().unwrap().mode = Close::FailOpenAndRetain;
    let start = Instant::now();
    let report = session.run_scenario(&Scenario {
        name: "partial open".into(),
        description: String::new(),
        steps: vec![ScenarioStep::OpenGui {
            instance_id: None,
            scale: 1.0,
        }],
    });
    assert!(!report.passed);
    let outcome = &report.outcomes[0];
    assert!(!outcome.passed);
    assert!(outcome.detail.contains("fixture open failure"));
    assert!(outcome.detail.contains("editor child detachment timed out"));
    assert!(session.take_teardown_warnings().is_empty());
    check(start);

    let start = open(&mut session, Close::Fail);
    assert!(
        matches!(session.close_gui(None), Err(HostError::GuiError(e)) if e.contains("editor") && e.contains("fixture close failure"))
    );
    check(start);

    let start = open(&mut session, Close::Retain);
    let parent = state.lock().unwrap().parent;
    conn.destroy_window(parent).unwrap().check().unwrap();
    assert!(
        matches!(session.unload_plugin(None), Err(HostError::GuiError(e)) if e.contains("editor") && e.contains("query_tree"))
    );
    check(start);
    load(&mut session);

    let start = open(&mut session, Close::Delayed);
    session.unload_plugin(None).unwrap();
    check(start);
    load(&mut session);
    let start = open(&mut session, Close::Delayed);
    drop(session);
    check(start);
}
