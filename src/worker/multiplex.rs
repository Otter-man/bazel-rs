//! A process for multiplex workers that implement WorkRequest.sandbox_dir.
//! Each lease owns a request directory. Startup files live in the process
//! root, independent of the lifetime of any particular lease.
use super::*;
use std::sync::mpsc;

pub(super) struct Group {
    pub root: PathBuf,
    pub log: PathBuf,
    server: OnceLock<Result<Server, String>>,
}

impl Group {
    pub fn new(base: &Path, name: &str) -> Self {
        Self {
            root: base.join(name).join("execroot"),
            log: base.join(format!("{name}.log")),
            server: OnceLock::new(),
        }
    }

    pub fn exchange(
        &self,
        slot: &Worker,
        request: &WorkRequest,
        interrupt: Option<&Arc<crate::interrupt::Interrupt>>,
    ) -> Result<WorkResponse, WorkerFailure> {
        let server = self
            .server
            .get_or_init(|| Server::start(self, slot))
            .as_ref()
            .map_err(|err| WorkerFailure::Start(err.clone()))?;
        let directory = slot
            .execroot
            .strip_prefix(&self.root)
            .expect("private request directory");
        server.send(request, &directory.to_string_lossy(), interrupt)
    }
}

type Reply = Result<WorkResponse, WorkerFailure>;
#[derive(Default)]
struct Dispatch {
    senders: HashMap<i32, mpsc::Sender<Reply>>,
    closed: bool,
}

impl Dispatch {
    fn close(&mut self, failure: WorkerFailure) {
        self.closed = true;
        for (_, tx) in self.senders.drain() {
            let _ = tx.send(Err(failure.clone()));
        }
    }

    fn deliver(&mut self, response: WorkResponse) -> bool {
        if let Some(tx) = self.senders.remove(&response.request_id) {
            let _ = tx.send(Ok(response));
            true
        } else {
            self.close(WorkerFailure::Request(format!(
                "unknown worker response id {}",
                response.request_id
            )));
            false
        }
    }
}

struct Server {
    child: Child,
    writer: Mutex<ChildStdin>,
    reader: Option<std::thread::JoinHandle<()>>,
    dispatch: Arc<Mutex<Dispatch>>,
    protocol: Protocol,
}

// Keep a separate copy of the initial input layout for process startup.
// No other lease can delete these paths while the JVM is loading classes.
fn mirror(from: &Path, to: &Path) -> io::Result<()> {
    for file in fs::read_dir(from)? {
        let file = file?;
        let dest = to.join(file.file_name());
        let ty = file.file_type()?;
        if ty.is_dir() {
            fs::create_dir(&dest)?;
            mirror(&file.path(), &dest)?;
        } else if ty.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(file.path())?, dest)?;
        } else if ty.is_file() {
            fs::hard_link(file.path(), dest)?;
        } else {
            return Err(io::Error::other("unexpected worker input type"));
        }
    }
    Ok(())
}

impl Server {
    fn start(group: &Group, slot: &Worker) -> Result<Self, String> {
        mirror(&slot.execroot, &group.root)
            .map_err(|e| format!("cannot stage worker startup files: {e}"))?;
        let mut process = Worker {
            id: slot.id,
            key: slot.key.clone(),
            execroot: group.root.clone(),
            log: group.log.clone(),
            process: None,
            in_flight: false,
            inputs: None,
            shared: None,
        };
        process.start()?;
        let Process {
            child,
            stdin,
            mut stdout,
        } = process.process.take().expect("started");
        let protocol = slot.key.protocol;
        let dispatch = Arc::new(Mutex::new(Dispatch::default()));
        let mut server = Self {
            child,
            writer: Mutex::new(stdin),
            reader: None,
            dispatch: dispatch.clone(),
            protocol,
        };
        let pid = server.child.id();
        server.reader = Some(
            std::thread::Builder::new()
                .name("worker-responses".into())
                .spawn(move || {
                    loop {
                        let mut recorded = Vec::new();
                        let result = match protocol {
                            Protocol::Proto => read_proto(&mut stdout, &mut recorded),
                            Protocol::Json => read_json(&mut stdout, &mut recorded),
                        };
                        let mut pending = dispatch.lock().unwrap_or_else(|e| e.into_inner());
                        match result {
                            Ok(response) => {
                                if pending.deliver(response) {
                                    continue;
                                }
                            }
                            Err(None) => pending.close(WorkerFailure::NoResponse),
                            Err(Some(error)) => pending.close(WorkerFailure::Unparseable {
                                recorded: String::from_utf8_lossy(&recorded).into_owned(),
                                error,
                            }),
                        }
                        // Also unblock a concurrent write to a broken worker.
                        let _ =
                            crate::git_process::signal_group(pid, rustix::process::Signal::KILL);
                        break;
                    }
                })
                .map_err(|e| e.to_string())?,
        );
        Ok(server)
    }
    fn send(
        &self,
        request: &WorkRequest,
        directory: &str,
        interrupt: Option<&Arc<crate::interrupt::Interrupt>>,
    ) -> Reply {
        let (tx, rx) = mpsc::channel();
        let bytes = request.for_directory(self.protocol, directory);
        {
            let mut pending = self.dispatch.lock().unwrap_or_else(|e| e.into_inner());
            if pending.closed {
                return Err(WorkerFailure::NoResponse);
            }
            pending.senders.insert(request.request_id, tx);
        }
        let registration = interrupt.map(|stop| {
            stop.register(
                crate::process_wrapper::Stopper::group(self.child.id()),
                crate::interrupt::Stop::Abrupt,
            )
        });
        {
            let mut writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(e) = writer.write_all(&bytes).and_then(|()| writer.flush()) {
                self.dispatch
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .close(WorkerFailure::Request(e.to_string()));
                let _ = crate::git_process::signal_group(
                    self.child.id(),
                    rustix::process::Signal::KILL,
                );
            }
        }
        let response = rx.recv().unwrap_or(Err(WorkerFailure::NoResponse));
        if registration.is_some_and(|r| r.interrupted()) {
            Err(WorkerFailure::Interrupted)
        } else {
            response
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = crate::git_process::signal_group(self.child.id(), rustix::process::Signal::KILL);
        let _ = self.child.kill();
        if let Some(thread) = self.reader.take() {
            let _ = thread.join();
        }
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replies_are_routed_by_id_and_closed_on_bad_input() {
        let mut pending = Dispatch::default();
        let (a, rx) = mpsc::channel();
        let (b, ry) = mpsc::channel();
        pending.senders.insert(1, a);
        pending.senders.insert(2, b);
        assert!(pending.deliver(WorkResponse {
            request_id: 2,
            output: "second".into(),
            ..Default::default()
        }));
        assert_eq!(ry.recv().unwrap().unwrap().output, "second");
        assert!(!pending.deliver(WorkResponse::default()));
        assert!(rx.recv().unwrap().is_err());
        assert!(pending.closed);
    }
    #[test]
    fn sandbox_path_is_on_the_wire() {
        let r = WorkRequest {
            request_id: 1,
            ..Default::default()
        };
        assert_eq!(
            r.for_directory(Protocol::Proto, "r1"),
            vec![6, 24, 1, 50, 2, 114, 49]
        );
        assert_eq!(
            r.for_directory(Protocol::Json, "r1"),
            b"{\"requestId\":1,\"sandboxDir\":\"r1\"}\n"
        );
    }
}
