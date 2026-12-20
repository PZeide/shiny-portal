mod buffers;
mod formats;
mod metadata;
mod stream;

use crate::{
    common::wayland_capture::{CaptureSession, CaptureTarget, DirectCapture, wait_for_events},
    config::Config,
};
use pipewire::{
    self as pw,
    spa::{self, pod::Pod, sys as spa_sys},
    stream::StreamState,
    types::ObjectType,
};
use std::{
    cell::RefCell,
    collections::HashMap,
    os::unix::net::UnixStream,
    rc::Rc,
    time::{Duration, Instant},
};
use stream::CastStream;
use tokio::sync::oneshot;

const START_TIMEOUT: Duration = Duration::from_secs(5);
const SERIAL_GRACE: Duration = Duration::from_millis(100);

struct Node {
    id: u32,
    serial: Option<u64>,
}

pub struct ScreencastThread {
    node: Node,
    stop: UnixStream,
}

impl ScreencastThread {
    pub async fn start_cast(
        cursor: bool,
        target: CaptureTarget,
        capture: DirectCapture,
        config: Config,
    ) -> anyhow::Result<Self> {
        let (stop, worker_stop) = UnixStream::pair()?;
        let (tx, rx) = oneshot::channel();
        let deadline = Instant::now() + START_TIMEOUT;
        std::thread::Builder::new()
            .name("shiny-screencast".into())
            .spawn(move || {
                let mut startup = Some(tx);
                if let Err(error) = run(
                    capture,
                    target,
                    cursor,
                    config,
                    worker_stop,
                    deadline,
                    &mut startup,
                ) {
                    if let Some(tx) = startup {
                        let _ = tx.send(Err(error));
                    } else {
                        tracing::debug!("screencast worker exited: {error:#}");
                    }
                }
            })?;

        // Dropping the socket also interrupts the worker if the caller cancels this future.
        let node = tokio::time::timeout_at(deadline.into(), rx).await???;
        Ok(Self { node, stop })
    }

    pub fn node_id(&self) -> u32 {
        self.node.id
    }
    pub fn pipewire_serial(&self) -> Option<u64> {
        self.node.serial
    }
    pub fn stop(self) {
        drop(self.stop);
    }
}

#[derive(Default)]
struct Readiness {
    node: Option<(u32, Instant)>,
    serials: HashMap<u32, u64>,
}
impl Readiness {
    fn observe_node(&mut self, id: u32, serial: Option<u64>) {
        if id == pw::constants::ID_ANY {
            return;
        }

        self.node.get_or_insert((id, Instant::now()));
        if let Some(serial) = serial {
            self.serials.insert(id, serial);
        }
    }

    fn ready(&self, now: Instant, deadline: Instant) -> Option<Node> {
        let (id, at) = self.node?;
        let serial = self.serials.get(&id).copied();

        // Send a late node immediately while the caller can still receive it.
        (serial.is_some() || at + SERIAL_GRACE >= deadline || now >= at + SERIAL_GRACE)
            .then_some(Node { id, serial })
    }

    fn finish_startup(
        &self,
        startup: &mut Option<oneshot::Sender<anyhow::Result<Node>>>,
        now: Instant,
        deadline: Instant,
    ) -> anyhow::Result<Option<Instant>> {
        if startup.is_none() {
            return Ok(None);
        }

        let wake = self
            .node
            .map_or(deadline, |(_, at)| deadline.min(at + SERIAL_GRACE));

        let Some(node) = self.ready(now, deadline) else {
            anyhow::ensure!(now < deadline, "PipeWire node startup timed out");
            return Ok(Some(wake));
        };

        if let Some(reply) = startup.take() {
            reply
                .send(Ok(node))
                .map_err(|_| anyhow::anyhow!("start cancelled"))?;
        }
        Ok(None)
    }
}

fn run(
    capture: DirectCapture,
    target: CaptureTarget,
    cursor: bool,
    config: Config,
    stop: UnixStream,
    deadline: Instant,
    startup: &mut Option<oneshot::Sender<anyhow::Result<Node>>>,
) -> anyhow::Result<()> {
    let session = CaptureSession::open(
        capture,
        &target,
        cursor,
        config.screencast_buffer_mode,
        stop.try_clone()?,
        deadline,
    )?;
    let conn = session.connection().clone();
    let state = Rc::new(RefCell::new(CastStream::new(session, config)?));
    let main_loop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&main_loop, None)?;
    let core = context.connect_rc(None)?;
    let fatal = Rc::new(RefCell::new(None));
    let core_error = fatal.clone();
    let _core_listener = core
        .add_listener_local()
        .error(move |id, _, _, reason| {
            if id == pw::core::PW_ID_CORE {
                *core_error.borrow_mut() = Some(reason.to_owned());
            }
        })
        .register();

    let registry = core.get_registry_rc()?;
    let readiness = Rc::new(RefCell::new(Readiness::default()));
    let _registry_listener = observe_registry(&registry, &readiness);
    let stream = pw::stream::StreamRc::new(
        core.clone(),
        "xdg-desktop-portal-shiny",
        pw::properties::properties! {
            "media.class" => "Video/Source",
            "node.name" => "xdg-desktop-portal-shiny",
            "node.description" => "Shiny screen capture",
        },
    )?;

    let _listener = observe_stream(&stream, &state, &readiness, &fatal)?;
    let offers = state.borrow().format_params();
    stream.connect(
        spa::utils::Direction::Output,
        None,
        pw::stream::StreamFlags::ALLOC_BUFFERS,
        &mut pods(&offers),
    )?;

    loop {
        let rc = main_loop.loop_().iterate(pw::loop_::Timeout::None);
        anyhow::ensure!(rc >= 0, "PipeWire loop failed: {rc}");
        if let Some(reason) = fatal.borrow_mut().take() {
            anyhow::bail!("PipeWire: {reason}");
        }

        let now = Instant::now();
        let mut wake = readiness.borrow().finish_startup(startup, now, deadline)?;

        // Parameter updates may synchronously call stream listeners. Release the state borrow first.
        let params = state.borrow_mut().advance(&stream, now)?;
        if let Some(params) = params {
            stream.update_params(&mut pods(&params))?;
            continue;
        }

        if let Some(next) = state.borrow().capture_deadline(now) {
            wake = Some(wake.map_or(next, |t| t.min(next)));
        }

        wait_for_events(&conn, &stop, Some(main_loop.loop_().fd()), wake)?;
    }
}

fn observe_registry(
    registry: &pw::registry::Registry,
    readiness: &Rc<RefCell<Readiness>>,
) -> pw::registry::Listener {
    let globals = readiness.clone();
    let removed = readiness.clone();
    registry
        .add_listener_local()
        .global(move |global| {
            if global.type_ == ObjectType::Node
                && let Some(serial) = global
                    .props
                    .as_ref()
                    .and_then(|p| p.get(&pw::keys::OBJECT_SERIAL))
                    .and_then(|s| s.parse().ok())
            {
                globals.borrow_mut().serials.insert(global.id, serial);
            }
        })
        .global_remove(move |id| {
            removed.borrow_mut().serials.remove(&id);
        })
        .register()
}

fn observe_stream(
    stream: &pw::stream::Stream,
    state: &Rc<RefCell<CastStream>>,
    readiness: &Rc<RefCell<Readiness>>,
    fatal: &Rc<RefCell<Option<String>>>,
) -> Result<pw::stream::StreamListener<Rc<RefCell<CastStream>>>, pw::Error> {
    let node = readiness.clone();
    let error = fatal.clone();
    let negotiation_error = fatal.clone();
    stream
        .add_local_listener_with_user_data(state.clone())
        .state_changed(move |stream, state, old, new| {
            state.borrow_mut().playing = matches!(new, StreamState::Streaming);
            match new {
                StreamState::Paused | StreamState::Streaming => node.borrow_mut().observe_node(
                    stream.node_id(),
                    stream
                        .properties()
                        .get(&pw::keys::OBJECT_SERIAL)
                        .and_then(|s| s.parse().ok()),
                ),
                StreamState::Error(reason) => *error.borrow_mut() = Some(reason.to_string()),
                StreamState::Unconnected if !matches!(old, StreamState::Unconnected) => {
                    *error.borrow_mut() = Some("stream disconnected".into())
                }
                _ => {}
            }
        })
        .param_changed(move |stream, state, id, pod| {
            if id != spa_sys::SPA_PARAM_Format {
                return;
            }

            let params = state.borrow_mut().set_format(stream, pod);
            let result = params.and_then(|params| {
                if let Some(params) = params {
                    stream.update_params(&mut pods(&params))?;
                }

                Ok(())
            });

            if let Err(err) = result {
                *negotiation_error.borrow_mut() = Some(err.to_string());
            }
        })
        .add_buffer(|_, state, ptr| state.borrow_mut().add_buffer(ptr))
        .remove_buffer(|_, state, ptr| state.borrow_mut().remove_buffer(ptr))
        .process(|_, state| state.borrow_mut().buffer_available = true)
        .register()
}

fn pods(params: &[Vec<u8>]) -> Vec<&Pod> {
    params
        .iter()
        .map(|p| Pod::from_bytes(p).expect("serialized SPA pod"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serial_can_arrive_before_or_after_the_node() {
        let deadline = Instant::now() + START_TIMEOUT;
        let mut state = Readiness::default();

        state.serials.insert(7, 1234);
        state.observe_node(7, None);
        assert_eq!(
            state.ready(Instant::now(), deadline).unwrap().serial,
            Some(1234)
        );

        let mut state = Readiness::default();
        state.observe_node(7, None);
        state.serials.insert(8, 42);
        let (_, observed) = state.node.unwrap();
        assert!(state.ready(observed, deadline).is_none());

        let node = state.ready(observed + SERIAL_GRACE, deadline).unwrap();
        assert_eq!((node.id, node.serial), (7, None));

        state.serials.insert(7, 99);
        assert_eq!(state.ready(observed, deadline).unwrap().serial, Some(99));
    }
}
