//! Discord Rich Presence over the local IPC pipe (`DiscordPresence.cpp`'s `QLocalSocket` part):
//! `\\.\pipe\discord-ipc-0..9`, handshake, `READY`, `PING`/`PONG`, rate-limited `SET_ACTIVITY` with the
//! `status_display_type` fallback (all decisions in [`crate::discord::DiscordState`]), 30 s retry while
//! wanted, 10 s handshake limit. Windows only; elsewhere the handle accepts commands and does nothing.

use tokio::sync::{mpsc, watch};

use crate::discord::ActivityInput;

/// What the UI asks of the presence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscordCommand {
    /// `DiscordPresence::setEnabled` (the settings switch).
    SetEnabled(bool),
    /// `DiscordPresence::setPlaying`.
    SetPlaying(ActivityInput),
    /// `DiscordPresence::setIdle`.
    SetIdle,
}

/// Link state for the UI.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DiscordLink {
    #[default]
    Off,
    Connecting,
    Ready,
    /// No Discord pipe answered (`unavailable`).
    Unavailable,
}

/// The running presence task.
#[derive(Debug, Clone)]
pub struct DiscordHandle {
    tx: mpsc::UnboundedSender<DiscordCommand>,
    link: watch::Receiver<DiscordLink>,
}

impl DiscordHandle {
    /// Starts the task on the current tokio runtime.
    pub fn spawn(enabled: bool) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let (link_tx, link) = watch::channel(DiscordLink::Off);
        tokio::spawn(imp::run(enabled, rx, link_tx));
        Self { tx, link }
    }

    pub fn send(&self, cmd: DiscordCommand) {
        let _ = self.tx.send(cmd);
    }

    pub fn link(&self) -> DiscordLink {
        *self.link.borrow()
    }

    pub fn watch_link(&self) -> watch::Receiver<DiscordLink> {
        self.link.clone()
    }
}

#[cfg(windows)]
mod imp {
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf};
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
    use tokio::sync::{mpsc, watch};
    use tokio::time::{Instant, sleep_until};

    use super::{DiscordCommand, DiscordLink};
    use crate::discord::{
        DISCORD_HANDSHAKE_MS, DISCORD_PIPE_COUNT, DISCORD_RETRY_MS, DiscordState, FlushPlan,
        FrameDecoder, IncomingEvent, encode_handshake, encode_pong, parse_incoming_frame,
    };

    fn now_ms() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }

    fn apply(state: &mut DiscordState, cmd: DiscordCommand) {
        match cmd {
            DiscordCommand::SetEnabled(on) => state.enabled = on,
            DiscordCommand::SetPlaying(input) => {
                let display_type = state.input.display_type;
                state.input = input;
                // A Discord that refused status_display_type keeps it off for this run
                state.input.display_type = display_type && state.input.display_type;
                state.playing = true;
            }
            DiscordCommand::SetIdle => state.playing = false,
        }
    }

    fn open_pipe() -> Option<NamedPipeClient> {
        (0..DISCORD_PIPE_COUNT).find_map(|i| ClientOptions::new().open(format!(r"\\.\pipe\discord-ipc-{i}")).ok())
    }

    pub async fn run(enabled: bool, mut rx: mpsc::UnboundedReceiver<DiscordCommand>, link: watch::Sender<DiscordLink>) {
        let mut state = DiscordState {
            enabled,
            ..DiscordState::default()
        };
        let mut nonce_counter: u64 = 0;
        loop {
            // Off: wait until it is wanted
            while !state.wanted() {
                match rx.recv().await {
                    Some(cmd) => apply(&mut state, cmd),
                    None => return,
                }
            }
            let _ = link.send(DiscordLink::Connecting);
            let Some(pipe) = open_pipe() else {
                let _ = link.send(DiscordLink::Unavailable);
                // The retry timer: back after 30 s, or at once when it is no longer wanted
                let retry_at = Instant::now() + Duration::from_millis(DISCORD_RETRY_MS as u64);
                loop {
                    tokio::select! {
                        _ = sleep_until(retry_at) => break,
                        cmd = rx.recv() => match cmd {
                            Some(cmd) => { apply(&mut state, cmd); if !state.wanted() { break; } }
                            None => return,
                        },
                    }
                }
                continue;
            };
            let (reader, writer) = tokio::io::split(pipe);
            let keep = session(&mut state, &mut rx, &link, reader, writer, &mut nonce_counter).await;
            state.on_disconnected();
            let _ = link.send(DiscordLink::Off);
            if !keep {
                return;
            }
            if state.wanted() {
                let retry_at = Instant::now() + Duration::from_millis(DISCORD_RETRY_MS as u64);
                loop {
                    tokio::select! {
                        _ = sleep_until(retry_at) => break,
                        cmd = rx.recv() => match cmd {
                            Some(cmd) => { apply(&mut state, cmd); if !state.wanted() { break; } }
                            None => return,
                        },
                    }
                }
            }
        }
    }

    /// One connected pipe; returns false when the command channel closed (shut down).
    async fn session(
        state: &mut DiscordState,
        rx: &mut mpsc::UnboundedReceiver<DiscordCommand>,
        link: &watch::Sender<DiscordLink>,
        mut reader: ReadHalf<NamedPipeClient>,
        mut writer: WriteHalf<NamedPipeClient>,
        nonce_counter: &mut u64,
    ) -> bool {
        if writer.write_all(&encode_handshake()).await.is_err() {
            return true;
        }
        let handshake_deadline = Instant::now() + Duration::from_millis(DISCORD_HANDSHAKE_MS as u64);
        let mut decoder = FrameDecoder::new();
        let mut buf = vec![0u8; 16 * 1024];
        let mut flush_at: Option<Instant> = None;
        let pid = i64::from(std::process::id());
        loop {
            // Flush whatever changed (the state machine rate-limits and diffs)
            if state.ready && flush_at.is_none_or(|t| t <= Instant::now()) {
                flush_at = None;
                *nonce_counter += 1;
                match state.plan_flush(now_ms(), pid, &nonce_counter.to_string()) {
                    FlushPlan::NoChange => {}
                    FlushPlan::WaitMs(ms) => flush_at = Some(Instant::now() + Duration::from_millis(ms.max(1) as u64)),
                    FlushPlan::Send { frame, .. } => {
                        if writer.write_all(&frame).await.is_err() {
                            return true;
                        }
                    }
                }
            }
            if !state.ready && Instant::now() >= handshake_deadline {
                return true;
            }
            let wake = if state.ready { flush_at } else { Some(handshake_deadline) };
            tokio::select! {
                n = reader.read(&mut buf) => {
                    let Ok(n) = n else { return true };
                    if n == 0 {
                        return true;
                    }
                    decoder.push(&buf[..n]);
                    loop {
                        let frame = match decoder.next_frame() {
                            Ok(Some(f)) => f,
                            Ok(None) => break,
                            Err(_) => return true,
                        };
                        match parse_incoming_frame(frame.op, &frame.body) {
                            IncomingEvent::Ping { payload } => {
                                if writer.write_all(&encode_pong(&payload)).await.is_err() {
                                    return true;
                                }
                            }
                            IncomingEvent::Close { .. } => return true,
                            IncomingEvent::Ready(_) => {
                                state.ready = true;
                                let _ = link.send(DiscordLink::Ready);
                            }
                            IncomingEvent::SetActivityReply { nonce, ok, .. } => {
                                // RetryWithoutDisplayType resets the rate limit: the loop's next flush resends
                                let _ = state.on_set_activity_reply(&nonce, ok);
                            }
                            _ => {}
                        }
                    }
                }
                cmd = rx.recv() => match cmd {
                    Some(cmd) => apply(state, cmd),
                    None => return false,
                },
                _ = async {
                    match wake {
                        Some(t) => sleep_until(t).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {}
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use tokio::sync::{mpsc, watch};

    use super::{DiscordCommand, DiscordLink};

    pub async fn run(_enabled: bool, mut rx: mpsc::UnboundedReceiver<DiscordCommand>, _link: watch::Sender<DiscordLink>) {
        while rx.recv().await.is_some() {}
    }
}
