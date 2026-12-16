use std::io;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use crate::protocol::{IPC_VERSION, Request, Response, ServiceCall, read_line, write_line};
use crate::{Cancellation, Plugin, PluginError, ServiceSpec, ToolResult};

type ServiceResult = Result<ToolResult, PluginError>;

pub struct ServiceClient {
    id: u64,
    output: Arc<Mutex<io::Stdout>>,
    replies: mpsc::Receiver<ServiceResult>,
    cancel: Cancellation,
}

impl ServiceClient {
    pub fn call(
        &mut self,
        service: &ServiceSpec,
        method: &str,
        arguments: serde_json::Value,
    ) -> ServiceResult {
        write_line(
            &mut *self.output.lock().unwrap(),
            &Response::ServiceCall {
                id: self.id,
                call: ServiceCall {
                    service: service.id.clone(),
                    version: service.version,
                    method: method.into(),
                    arguments,
                },
            },
        )
        .map_err(|error| PluginError::new("transport", error.to_string()))?;
        while !self.cancel.is_cancelled() {
            match self.replies.recv_timeout(Duration::from_millis(25)) {
                Ok(reply) => return reply,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        Err(PluginError::new("cancelled", "service call cancelled"))
    }
}

struct ActiveCall {
    id: u64,
    cancel: Cancellation,
    service_replies: mpsc::SyncSender<ServiceResult>,
}

pub fn run(plugin: impl Plugin) -> io::Result<()> {
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let output = Arc::new(Mutex::new(io::stdout()));
    let Some(Request::Hello {
        id,
        version,
        context,
    }) = read_line(&mut input)?
    else {
        return Err(io::Error::other("expected plugin handshake"));
    };
    let registration = if version == IPC_VERSION {
        plugin.activate(context)
    } else {
        Err(PluginError::new(
            "incompatible_version",
            "expected IPC version 1",
        ))
    };
    let registration = match registration {
        Ok(registration) => registration,
        Err(error) => {
            return write_line(&mut *output.lock().unwrap(), &Response::Error { id, error });
        }
    };
    let plugin = Arc::new(plugin);
    let result = (|| {
        write_line(
            &mut *output.lock().unwrap(),
            &Response::Ready {
                id,
                version,
                registration,
            },
        )?;
        let active = Arc::new(Mutex::new(None::<ActiveCall>));
        let mut worker: Option<thread::JoinHandle<()>> = None;
        let result = loop {
            let request = match read_line(&mut input) {
                Ok(Some(request)) => request,
                Ok(None) => break Ok(()),
                Err(error) => break Err(error),
            };
            let id = match request {
                Request::Tool { id, .. } | Request::Model { id, .. } => id,
                Request::Cancel { id } => {
                    if let Some(call) = active
                        .lock()
                        .unwrap()
                        .as_ref()
                        .filter(|entry| entry.id == id)
                    {
                        call.cancel.cancel();
                    }
                    continue;
                }
                Request::ServiceReply { id, result } => {
                    if let Some(call) = active.lock().unwrap().as_ref().filter(|call| call.id == id)
                    {
                        let _ = call.service_replies.try_send(result);
                    }
                    continue;
                }
                Request::Event { event } => {
                    plugin.event(event);
                    continue;
                }
                Request::Shutdown => break Ok(()),
                Request::Hello { .. } => break Err(io::Error::other("duplicate plugin handshake")),
            };
            let cancel = Cancellation::default();
            let (service_replies, replies) = mpsc::sync_channel(1);
            {
                let mut current = active.lock().unwrap();
                if current.is_some() {
                    let response = Response::Error {
                        id,
                        error: PluginError::new("busy", "another call is running"),
                    };
                    if let Err(error) = write_line(&mut *output.lock().unwrap(), &response) {
                        break Err(error);
                    }
                    continue;
                }
                *current = Some(ActiveCall {
                    id,
                    cancel: cancel.clone(),
                    service_replies,
                });
            }
            if let Some(previous) = worker.take() {
                let _ = previous.join();
            }
            let active = active.clone();
            let plugin = plugin.clone();
            let output = output.clone();
            worker = Some(thread::spawn(move || {
                let mut services = ServiceClient {
                    id,
                    output: output.clone(),
                    replies,
                    cancel: cancel.clone(),
                };
                let result = match request {
                    Request::Tool { call, .. } => plugin
                        .call_with_services(call, cancel, &mut services)
                        .map(|result| Response::ToolResult { id, result }),
                    Request::Model { request, .. } => {
                        let mut emit = |delta| {
                            let _ = write_line(
                                &mut *output.lock().unwrap(),
                                &Response::Text { id, delta },
                            );
                        };
                        plugin
                            .model_with_services(request, cancel, &mut emit, &mut services)
                            .map(|result| Response::ModelResult { id, result })
                    }
                    _ => unreachable!(),
                };
                let response = result.unwrap_or_else(|error| Response::Error { id, error });
                let mut current = active.lock().unwrap();
                let _ = write_line(&mut *output.lock().unwrap(), &response);
                *current = None;
            }));
        };
        if let Some(call) = active.lock().unwrap().as_ref() {
            call.cancel.cancel();
        }
        if let Some(worker) = worker {
            let _ = worker.join();
        }
        result
    })();
    plugin.deactivate();
    result
}
