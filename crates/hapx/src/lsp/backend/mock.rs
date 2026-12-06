// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! In-memory mock backend for broker tests.
//!
//! A [`MockBackendSpawner`] owns one [`MockStep`] script per project and
//! implements [`BackendSpawner`] by handing the broker one side of a
//! `lsp_server::Connection::memory()` pair while a driver thread on the other
//! side asserts expectations and produces scripted messages. Every receive is
//! bounded so a mismatched script fails with a detailed report instead of
//! hanging forever.

use std::{
    ffi::OsString,
    path::PathBuf,
    sync::{Arc, Condvar, Mutex},
    time::Duration,
};

use anyhow::Result;
use lsp_server::{Connection, ErrorCode, Message, Notification, Request, Response};
use serde_json::Value;

use crate::lsp::{
    BackendSpawner, BrokerEvent, ProjectId,
    admission::{self, MailboxReceiver, MailboxSender},
    backend::{BackendConnection, BackendPlan, BackendStdin},
};

const STEP_TIMEOUT: Duration = Duration::from_secs(60);

/// A releasable gate a mock backend can wait on.
///
/// It models a backend that stops reading its stdin. A test holds the gate and
/// releases it before it finishes, so a stuck script never leaves a mock thread
/// waiting after the test is over.
#[derive(Debug, Clone, Default)]
pub struct Gate(Arc<(Mutex<bool>, Condvar)>);

impl Gate {
    pub fn new() -> Self {
        Self::default()
    }

    /// Block until [`Gate::release`] is called.
    pub fn wait(&self) {
        let (released, signal) = &*self.0;
        let mut released = released
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while !*released {
            released = signal
                .wait(released)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    /// Release every waiter.
    pub fn release(&self) {
        let (released, signal) = &*self.0;
        *released
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
        signal.notify_all();
    }
}

/// One scripted step for the driver thread of a mock backend.
#[derive(Debug, Clone)]
pub enum MockStep {
    /// Read one request; assert its method and params, then reply.
    /// A `None` `respond` produces an internal-error response.
    ExpectRequest {
        method: &'static str,
        assert_params: Option<fn(&Value)>,
        respond: Option<Value>,
    },
    /// Read one notification; assert its method and params.
    ExpectNotification {
        method: &'static str,
        assert_params: Option<fn(&Value)>,
    },
    /// Send a request of our own to the broker (its ID will be remapped).
    SendRequest(Request),
    /// Send a notification of our own to the broker.
    SendNotification(Notification),
    /// Stop reading stdin until the gate is released: a backend that has
    /// stopped consuming its input, so its mailbox fills.
    Hold(Gate),
    /// Report backend exit with `i32` and end the script.
    Exit(i32),
}

/// One plan a spawner was actually asked to launch.
///
/// Recorded by [`MockBackendSpawner`] so broker tests can assert the argv the
/// production spawner would receive, not just the helper that builds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedPlan {
    pub project: ProjectId,
    pub root: PathBuf,
    pub program: PathBuf,
    pub entry: PathBuf,
    pub args: Vec<OsString>,
}

/// Scripted spawner; `scripts[project.0]` is the script for that project.
#[derive(Debug, Clone, Default)]
pub struct MockBackendSpawner {
    pub scripts: Vec<Vec<MockStep>>,
    /// Every plan passed to [`BackendSpawner::spawn`], in call order.
    pub plans: Arc<Mutex<Vec<RecordedPlan>>>,
}

impl BackendSpawner for MockBackendSpawner {
    fn spawn(
        &self,
        plan: &BackendPlan,
        broker_tx: MailboxSender<BrokerEvent>,
    ) -> Result<BackendConnection> {
        self.plans
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(RecordedPlan {
                project: plan.project,
                root: plan.root.clone(),
                program: plan.program.clone(),
                entry: plan.entry.clone(),
                args: plan.extra_args.clone(),
            });
        let steps = self
            .scripts
            .get(plan.project.0)
            .cloned()
            .unwrap_or_default();
        let (broker_side, mock_side) = Connection::memory();
        let project = plan.project;

        // The broker's stdin handle is the bounded mailbox, exactly as for a
        // real child; the mock driver is its only consumer, so a script that
        // stops reading fills it the way a stuck child does.
        let (stdin, mailbox) = admission::backend_stdin(plan);

        // Forward everything the mock writes to the broker event channel.
        let forwarder_tx = broker_tx.clone();
        let mock_receiver = broker_side.receiver;
        std::thread::Builder::new()
            .name(format!("hapx-lsp-mock-forwarder-{}", project.0))
            .spawn(move || {
                while let Ok(message) = mock_receiver.recv() {
                    if forwarder_tx
                        .send(BrokerEvent::Backend { project, message })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .expect("forwarder thread must spawn");

        // Drive the scripted behavior on the other side of the pair.
        std::thread::Builder::new()
            .name(format!("hapx-lsp-mock-{}", project.0))
            .spawn(move || run_script(mock_side, mailbox, steps, project, broker_tx))
            .expect("mock driver thread must spawn");

        Ok(BackendConnection {
            stdin: BackendStdin::from_mailbox(stdin),
            process: None,
        })
    }
}

fn run_script(
    side: Connection,
    mailbox: MailboxReceiver<Message>,
    steps: Vec<MockStep>,
    project: crate::lsp::ProjectId,
    broker_tx: MailboxSender<BrokerEvent>,
) {
    let mut steps = steps.into_iter();
    loop {
        let Some(step) = steps.next() else {
            panic!(
                "mock script for project {} ended without an Exit step",
                project.0
            );
        };
        match step {
            MockStep::ExpectRequest {
                method,
                assert_params,
                respond,
            } => {
                let message = receive(&mailbox, project, method);
                match message {
                    Message::Request(request) if request.method == method => {
                        if let Some(check) = assert_params {
                            check(&request.params);
                        }
                        let response = match respond {
                            Some(result) => Response::new_ok(request.id, result),
                            None => Response::new_err(
                                request.id,
                                ErrorCode::InternalError as i32,
                                "mock backend failure".to_owned(),
                            ),
                        };
                        side.sender.send(response.into()).expect("mock send");
                    }
                    actual => {
                        panic!(
                            "mock project {} expected request `{method}`, got {actual:?}",
                            project.0
                        );
                    }
                }
            }
            MockStep::ExpectNotification {
                method,
                assert_params,
            } => {
                let message = receive(&mailbox, project, method);
                match message {
                    Message::Notification(notification) if notification.method == method => {
                        if let Some(check) = assert_params {
                            check(&notification.params);
                        }
                    }
                    actual => {
                        panic!(
                            "mock project {} expected notification `{method}`, got {actual:?}",
                            project.0
                        );
                    }
                }
            }
            MockStep::SendRequest(request) => {
                side.sender
                    .send(Message::Request(request))
                    .expect("mock send");
            }
            MockStep::SendNotification(notification) => {
                side.sender
                    .send(Message::Notification(notification))
                    .expect("mock send");
            }
            MockStep::Hold(gate) => gate.wait(),
            MockStep::Exit(code) => {
                broker_tx
                    .send(BrokerEvent::BackendExited { project, code })
                    .expect("the broker is still running");
                break;
            }
        }
    }
}

fn receive(
    mailbox: &MailboxReceiver<Message>,
    project: crate::lsp::ProjectId,
    expected: &str,
) -> Message {
    mailbox.recv_timeout(STEP_TIMEOUT).unwrap_or_else(|_| {
        panic!(
            "mock project {} timed out waiting for `{expected}`",
            project.0
        )
    })
}
