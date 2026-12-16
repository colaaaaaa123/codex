//! Directory inbox for `codex exec --inbox <DIR>` on Windows.
//!
//! Every regular `*.md` file directly in the directory is one user message. Exec steers new
//! messages into the active turn and starts a follow-up turn for any it could not deliver. A
//! message stays in the directory until the model reads it or a turn starts with it, then moves
//! into `delivered/`. A file named `interrupt` interrupts the active turn.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use codex_app_server_client::AppServerClient;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::CyberAccessProgram;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ThreadBackgroundTerminalsListParams;
use codex_app_server_protocol::ThreadBackgroundTerminalsListResponse;
use codex_app_server_protocol::ThreadBackgroundTerminalsTerminateParams;
use codex_app_server_protocol::ThreadBackgroundTerminalsTerminateResponse;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::TurnInterruptParams;
use codex_app_server_protocol::TurnInterruptResponse;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::TurnStartResponse;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::TurnSteerParams;
use codex_app_server_protocol::TurnSteerResponse;
use codex_app_server_protocol::UserInput;
use serde_json::Value;
use tokio::time::Interval;
use tokio::time::MissedTickBehavior;
use tracing::warn;
use uuid::Uuid;

use crate::Cli;
use crate::RequestIdSequencer;
use crate::cli::Command;
use crate::decode_prompt_bytes;
use crate::event_processor::EventProcessor;
use crate::send_request_with_response;

const INTERRUPT_FILE: &str = "interrupt";
const DELIVERED_DIR: &str = "delivered";

pub(crate) fn validate(cli: &Cli) -> anyhow::Result<()> {
    if cli.inbox.is_none() {
        return Ok(());
    }
    anyhow::ensure!(cfg!(windows), "--inbox is only supported on Windows");
    anyhow::ensure!(
        cli.remote.is_none() && !cli.cloud.enabled,
        "--inbox is not supported with --remote or --cloud"
    );
    anyhow::ensure!(
        !matches!(cli.command, Some(Command::Review(_))),
        "--inbox is not supported with `codex exec review`"
    );
    Ok(())
}

pub(crate) struct Inbox {
    dir: PathBuf,
    timer: Interval,
    /// Undelivered messages keyed and ordered by file name.
    messages: BTreeMap<String, Message>,
    /// Delivered files still waiting to move into `delivered/`.
    unmoved: BTreeSet<String>,
    /// Files already reported as unreadable.
    unreadable: HashSet<String>,
    output_schema: Option<Value>,
    cyber_access_program: Option<CyberAccessProgram>,
    interrupt_sent: bool,
    turn_commands: HashSet<String>,
    turn_status: Option<TurnStatus>,
}

struct Message {
    text: String,
    /// Client message id of the steer sent during the current turn.
    steer_id: Option<String>,
    /// Codex recorded the steer. Core also records steers left pending when a turn ends, which
    /// the model never reads, so delivery waits for an item the model starts after it.
    recorded: bool,
}

impl Inbox {
    pub(crate) fn open(dir: PathBuf) -> anyhow::Result<Self> {
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create inbox {}", dir.display()))?;
        let mut timer = tokio::time::interval(Duration::from_secs(1));
        timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
        Ok(Self {
            dir,
            timer,
            messages: BTreeMap::new(),
            unmoved: BTreeSet::new(),
            unreadable: HashSet::new(),
            output_schema: None,
            cyber_access_program: None,
            interrupt_sent: false,
            turn_commands: HashSet::new(),
            turn_status: None,
        })
    }

    /// Per-turn options that follow-up turns repeat from the first turn.
    pub(crate) fn set_turn_options(
        &mut self,
        output_schema: Option<Value>,
        cyber_access_program: Option<CyberAccessProgram>,
    ) {
        self.output_schema = output_schema;
        self.cyber_access_program = cyber_access_program;
    }

    /// Reads the directory, then interrupts or steers the active turn.
    pub(crate) async fn poll(
        &mut self,
        client: &AppServerClient,
        request_ids: &mut RequestIdSequencer,
        thread_id: &str,
        turn_id: &str,
        processor: &mut dyn EventProcessor,
    ) {
        if self.scan(processor) && !self.interrupt_sent {
            self.interrupt_sent = true;
            if let Err(err) = send_request_with_response::<TurnInterruptResponse>(
                client,
                ClientRequest::TurnInterrupt {
                    request_id: request_ids.next(),
                    params: TurnInterruptParams {
                        thread_id: thread_id.to_string(),
                        turn_id: turn_id.to_string(),
                    },
                },
                "turn/interrupt",
            )
            .await
            {
                self.interrupt_sent = false;
                warning(processor, format!("inbox interrupt failed: {err}"));
            }
        }
        // Messages that arrive after an interrupt wait for the follow-up turn.
        if self.interrupt_sent {
            return;
        }
        for (name, message) in &mut self.messages {
            if message.steer_id.is_some() {
                continue;
            }
            let steer_id = Uuid::new_v4().to_string();
            message.steer_id = Some(steer_id.clone());
            if let Err(err) = send_request_with_response::<TurnSteerResponse>(
                client,
                ClientRequest::TurnSteer {
                    request_id: request_ids.next(),
                    params: TurnSteerParams {
                        thread_id: thread_id.to_string(),
                        client_user_message_id: Some(steer_id),
                        input: vec![text_input(&message.text)],
                        expected_turn_id: turn_id.to_string(),
                        ..Default::default()
                    },
                },
                "turn/steer",
            )
            .await
            {
                warning(
                    processor,
                    format!("inbox message {name} was not steered: {err}"),
                );
            }
        }
    }

    /// Records deliveries, commands and the end of the current turn from its notifications.
    pub(crate) fn observe(
        &mut self,
        notification: &ServerNotification,
        processor: &mut dyn EventProcessor,
    ) {
        match notification {
            ServerNotification::ItemStarted(notification) => match &notification.item.payload {
                ThreadItemPayload::UserMessage { .. } => {
                    self.mark_recorded(&notification.item.payload);
                }
                payload => {
                    if let ThreadItemPayload::CommandExecution { id, .. } = payload {
                        self.turn_commands.insert(id.clone());
                    }
                    self.deliver_read(processor);
                }
            },
            ServerNotification::ItemCompleted(notification) => {
                self.mark_recorded(&notification.item.payload);
            }
            ServerNotification::TurnCompleted(notification) => {
                self.turn_status = Some(notification.turn.status.clone());
            }
            _ => {}
        }
    }

    /// Starts a follow-up turn with the undelivered messages when the current turn completed or
    /// was interrupted through the inbox. Returns its id, or `None` when exec should finish.
    pub(crate) async fn next_turn(
        &mut self,
        client: &AppServerClient,
        request_ids: &mut RequestIdSequencer,
        thread_id: &str,
        processor: &mut dyn EventProcessor,
    ) -> anyhow::Result<Option<String>> {
        let status = self.turn_status.take();
        let commands = std::mem::take(&mut self.turn_commands);
        let interrupted =
            std::mem::take(&mut self.interrupt_sent) && status == Some(TurnStatus::Interrupted);
        for message in self.messages.values_mut() {
            message.steer_id = None;
            message.recorded = false;
        }
        if interrupted {
            // Interrupting a turn leaves the commands it started running.
            stop_commands(client, request_ids, thread_id, &commands, processor).await;
        } else if status != Some(TurnStatus::Completed) {
            return Ok(None);
        }
        self.scan(processor);
        if self.messages.is_empty() {
            return Ok(None);
        }
        let response: TurnStartResponse = send_request_with_response(
            client,
            ClientRequest::TurnStart {
                request_id: request_ids.next(),
                params: TurnStartParams {
                    thread_id: thread_id.to_string(),
                    turn_trigger: Some("exec".to_string()),
                    input: self
                        .messages
                        .values()
                        .map(|message| text_input(&message.text))
                        .collect(),
                    output_schema: self.output_schema.clone(),
                    cyber_access_program: self.cyber_access_program,
                    ..Default::default()
                },
            },
            "turn/start",
        )
        .await
        .map_err(anyhow::Error::msg)?;
        for name in std::mem::take(&mut self.messages).into_keys() {
            self.deliver(name, processor);
        }
        Ok(Some(response.turn.id))
    }

    fn mark_recorded(&mut self, item: &ThreadItemPayload) {
        if let ThreadItemPayload::UserMessage {
            client_id: Some(client_id),
            ..
        } = item
            && let Some(message) = self
                .messages
                .values_mut()
                .find(|message| message.steer_id.as_ref() == Some(client_id))
        {
            message.recorded = true;
        }
    }

    /// Delivers the recorded steers once the model starts an item after them.
    fn deliver_read(&mut self, processor: &mut dyn EventProcessor) {
        let read: Vec<String> = self
            .messages
            .iter()
            .filter(|(_, message)| message.recorded)
            .map(|(name, _)| name.clone())
            .collect();
        for name in read {
            self.messages.remove(&name);
            self.deliver(name, processor);
        }
    }

    /// Reads new messages and reports whether an `interrupt` file was present.
    fn scan(&mut self, processor: &mut dyn EventProcessor) -> bool {
        for name in std::mem::take(&mut self.unmoved) {
            self.deliver(name, processor);
        }
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(err) => {
                warning(
                    processor,
                    format!("failed to read inbox {}: {err}", self.dir.display()),
                );
                return false;
            }
        };
        let mut interrupt = false;
        let mut present = HashSet::new();
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
                continue;
            }
            if name == INTERRUPT_FILE {
                interrupt = true;
                if let Err(err) = std::fs::remove_file(entry.path()) {
                    warning(
                        processor,
                        format!("failed to remove inbox interrupt file: {err}"),
                    );
                }
                continue;
            }
            let is_message = Path::new(&name)
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("md"));
            if !is_message || self.unmoved.contains(&name) {
                continue;
            }
            present.insert(name.clone());
            if self.messages.contains_key(&name) {
                continue;
            }
            let text = std::fs::read(entry.path())
                .map_err(|err| err.to_string())
                .and_then(|bytes| decode_prompt_bytes(&bytes).map_err(|err| err.to_string()));
            match text {
                Ok(text) => {
                    self.unreadable.remove(&name);
                    self.messages.insert(
                        name,
                        Message {
                            text,
                            steer_id: None,
                            recorded: false,
                        },
                    );
                }
                Err(err) => {
                    if self.unreadable.insert(name.clone()) {
                        warning(
                            processor,
                            format!("failed to read inbox message {name}: {err}"),
                        );
                    }
                }
            }
        }
        // A writer may withdraw a message it no longer wants delivered.
        self.messages.retain(|name, _| present.contains(name));
        self.unreadable.retain(|name| present.contains(name));
        interrupt
    }

    /// Moves a delivered message into `delivered/`, retrying on the next scan after a failure.
    fn deliver(&mut self, name: String, processor: &mut dyn EventProcessor) {
        if let Err(err) = self.move_to_delivered(&name) {
            warning(
                processor,
                format!("failed to move delivered inbox message {name}: {err}"),
            );
            self.unmoved.insert(name);
        }
    }

    fn move_to_delivered(&self, name: &str) -> std::io::Result<()> {
        let delivered = self.dir.join(DELIVERED_DIR);
        std::fs::create_dir_all(&delivered)?;
        let path = Path::new(name);
        let stem = path.file_stem().unwrap_or_default().to_string_lossy();
        let extension = path.extension().unwrap_or_default().to_string_lossy();
        let mut target = delivered.join(name);
        let mut suffix = 1;
        while target.try_exists()? {
            target = delivered.join(format!("{stem}-{suffix}.{extension}"));
            suffix += 1;
        }
        std::fs::rename(self.dir.join(name), target)
    }
}

/// Waits for the next inbox poll; never completes without an inbox.
pub(crate) async fn tick(inbox: &mut Option<Inbox>) {
    match inbox {
        Some(inbox) => {
            inbox.timer.tick().await;
        }
        None => std::future::pending().await,
    }
}

async fn stop_commands(
    client: &AppServerClient,
    request_ids: &mut RequestIdSequencer,
    thread_id: &str,
    commands: &HashSet<String>,
    processor: &mut dyn EventProcessor,
) {
    if commands.is_empty() {
        return;
    }
    let mut process_ids = Vec::new();
    let mut cursor = None;
    loop {
        let page = send_request_with_response::<ThreadBackgroundTerminalsListResponse>(
            client,
            ClientRequest::ThreadBackgroundTerminalsList {
                request_id: request_ids.next(),
                params: ThreadBackgroundTerminalsListParams {
                    thread_id: thread_id.to_string(),
                    cursor,
                    limit: None,
                },
            },
            "thread/backgroundTerminals/list",
        )
        .await;
        let page = match page {
            Ok(page) => page,
            Err(err) => {
                warning(
                    processor,
                    format!("failed to list interrupted commands: {err}"),
                );
                return;
            }
        };
        process_ids.extend(
            page.data
                .into_iter()
                .filter(|terminal| commands.contains(&terminal.item_id))
                .map(|terminal| terminal.process_id),
        );
        let Some(next) = page.next_cursor else {
            break;
        };
        cursor = Some(next);
    }
    for process_id in process_ids {
        if let Err(err) = send_request_with_response::<ThreadBackgroundTerminalsTerminateResponse>(
            client,
            ClientRequest::ThreadBackgroundTerminalsTerminate {
                request_id: request_ids.next(),
                params: ThreadBackgroundTerminalsTerminateParams {
                    thread_id: thread_id.to_string(),
                    process_id,
                },
            },
            "thread/backgroundTerminals/terminate",
        )
        .await
        {
            warning(
                processor,
                format!("failed to stop an interrupted command: {err}"),
            );
        }
    }
}

fn text_input(text: &str) -> UserInput {
    UserInput::Text {
        text: text.to_string(),
        text_elements: Vec::new(),
    }
}

fn warning(processor: &mut dyn EventProcessor, message: String) {
    warn!("{message}");
    let _ = processor.process_warning(message);
}
