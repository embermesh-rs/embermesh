//! A bare-radio test role: sends the frames it is given, records what it hears and what
//! happened to its transmissions. It stands in for a mesh node when the medium and the runner
//! are tested without the real roles.

use std::collections::VecDeque;

use embermesh::effects::{Effects, RebootKind, SaveMask};
use embermesh::role::{MeshEvent, Persist, Role, SaveFailed, Sys};
use embermesh::storage::{SliceSource, Storage, StoreError};
use meshcore::consts::MAX_TRANS_UNIT;
use meshcore::radio::{Radio, RxMeta, TxOutcome};

/// File holding the boot counter.
pub const COUNTER_PATH: &str = "/probe/boots";
/// File holding the note written by the `save` console command.
pub const NOTE_PATH: &str = "/probe/note";

/// Delay before a refused or deferred frame is tried again.
pub const PROBE_RETRY_MS: u32 = 50;

/// One received frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Heard {
    /// The node's wrapped millisecond clock when it was read.
    pub at_ms: u32,
    /// The frame.
    pub bytes: Vec<u8>,
    /// Receive metadata.
    pub meta: RxMeta,
}

/// A node that is just a radio.
#[derive(Debug)]
pub struct ProbeRole<R: Radio> {
    radio: R,
    /// Check `is_receiving` before sending (as the dispatcher does). Off sends blind, which is
    /// how a listen-before-talk refusal is provoked.
    pub listen_first: bool,
    queue: VecDeque<Vec<u8>>,
    in_flight: bool,
    retry_at: Option<u32>,
    heard: Vec<Heard>,
    outcomes: Vec<(u32, TxOutcome)>,
    line: Vec<u8>,
    boots: u32,
    note: String,
    staged_note: Option<String>,
}

impl<R: Radio> ProbeRole<R> {
    /// A probe over `radio`.
    pub fn new(radio: R) -> Self {
        Self {
            radio,
            listen_first: true,
            queue: VecDeque::new(),
            in_flight: false,
            retry_at: None,
            heard: Vec::new(),
            outcomes: Vec::new(),
            line: Vec::new(),
            boots: 0,
            note: String::new(),
            staged_note: None,
        }
    }

    /// Boots over `radio`: counts this boot in `storage` and reloads the saved note, so a
    /// rebuilt node shows what survived. Console commands: `save <text>`, `reboot`, `poweroff`,
    /// `erase`, `boots`, `note`.
    ///
    /// # Errors
    ///
    /// A [`StoreError`] if the counter cannot be written.
    pub async fn boot<S: Storage>(radio: R, storage: &mut S) -> Result<Self, StoreError> {
        let mut p = Self::new(radio);
        let mut b = [0u8; 4];
        if let Ok(4) = storage.read(COUNTER_PATH, 0, &mut b).await {
            p.boots = u32::from_le_bytes(b);
        }
        p.boots += 1;
        storage
            .write_atomic(COUNTER_PATH, &mut SliceSource::new(&p.boots.to_le_bytes()))
            .await?;
        let mut buf = [0u8; 128];
        if let Ok(n) = storage.read(NOTE_PATH, 0, &mut buf).await {
            p.note = String::from_utf8_lossy(&buf[..n]).into_owned();
        }
        Ok(p)
    }

    /// How many times this volume has booted a probe.
    pub fn boots(&self) -> u32 {
        self.boots
    }

    /// The note loaded at boot or saved since.
    pub fn note(&self) -> &str {
        &self.note
    }

    fn command(&mut self, line: &str, sys: &mut Sys<'_>, fx: &mut Effects) {
        let (cmd, arg) = line.split_once(' ').unwrap_or((line, ""));
        let reply = match cmd {
            "save" => {
                self.staged_note = Some(arg.chars().take(100).collect());
                fx.save |= SaveMask::PREFS;
                "OK".to_string()
            }
            "reboot" => {
                fx.reboot = Some(RebootKind::Normal);
                "rebooting".to_string()
            }
            "poweroff" => {
                fx.power_off = true;
                "powering off".to_string()
            }
            "erase" => {
                fx.factory_reset = true;
                fx.reboot = Some(RebootKind::Normal);
                "erasing".to_string()
            }
            "boots" => format!("boot {}", self.boots),
            "note" => format!("note={}", self.note),
            _ => "unknown command".to_string(),
        };
        sys.console.write(format!("  -> {reply}\r\n").as_bytes());
    }

    /// Queues a frame to send.
    pub fn queue_tx(&mut self, frame: &[u8]) {
        self.queue.push_back(frame.to_vec());
    }

    /// Takes the frames heard since the last call.
    pub fn take_heard(&mut self) -> Vec<Heard> {
        std::mem::take(&mut self.heard)
    }

    /// Takes the transmission outcomes since the last call, with the clock they were seen at.
    pub fn take_outcomes(&mut self) -> Vec<(u32, TxOutcome)> {
        std::mem::take(&mut self.outcomes)
    }

    /// Frames still waiting to be sent.
    pub fn pending(&self) -> usize {
        self.queue.len() + usize::from(self.in_flight)
    }

    /// The radio.
    pub fn radio(&self) -> &R {
        &self.radio
    }
}

impl<R: Radio> Role for ProbeRole<R> {
    fn on_event(&mut self, _ev: MeshEvent, sys: &mut Sys<'_>) -> Effects {
        let now = sys.env.ms.millis();
        let mut fx = Effects::NONE;
        let mut cbuf = [0u8; 64];
        loop {
            let n = sys.console.read(&mut cbuf);
            if n == 0 {
                break;
            }
            for &b in &cbuf[..n] {
                if b == b'\r' || b == b'\n' {
                    if !self.line.is_empty() {
                        let l =
                            String::from_utf8_lossy(&std::mem::take(&mut self.line)).into_owned();
                        self.command(&l, sys, &mut fx);
                    }
                } else if self.line.len() < 160 {
                    self.line.push(b);
                }
            }
        }
        let mut buf = [0u8; MAX_TRANS_UNIT];
        while let Some(meta) = self.radio.recv_raw(&mut buf) {
            self.heard.push(Heard {
                at_ms: now,
                bytes: buf[..usize::from(meta.len)].to_vec(),
                meta,
            });
        }
        if let Some(out) = self.radio.take_send_outcome() {
            self.outcomes.push((now, out));
            self.radio.on_send_finished();
            self.in_flight = false;
            if matches!(out, TxOutcome::LbtRefused | TxOutcome::Gated) {
                self.retry_at = Some(now.wrapping_add(PROBE_RETRY_MS));
            } else {
                self.queue.pop_front();
            }
        }
        let wait = self
            .retry_at
            .is_some_and(|t| (now.wrapping_sub(t) as i32) < 0);
        if !self.in_flight && !wait && !self.queue.is_empty() {
            self.retry_at = None;
            if self.listen_first && self.radio.is_receiving() {
                self.retry_at = Some(now.wrapping_add(PROBE_RETRY_MS));
            } else if let Some(f) = self.queue.front() {
                match self.radio.start_send_raw(f) {
                    Ok(()) => self.in_flight = true,
                    Err(_) => {
                        self.queue.pop_front();
                    }
                }
            }
        }
        fx
    }

    fn next_deadline(&self, now_ms: u32) -> Option<u32> {
        if self.in_flight {
            return None;
        }
        if self.queue.is_empty() {
            return None;
        }
        Some(self.retry_at.unwrap_or(now_ms))
    }
}

impl<R: Radio, S: Storage> Persist<S> for ProbeRole<R> {
    async fn save(&mut self, mask: SaveMask, storage: &mut S) -> Result<(), SaveFailed> {
        if !mask.contains(SaveMask::PREFS) {
            return Ok(());
        }
        let Some(note) = self.staged_note.take() else {
            return Ok(());
        };
        match storage
            .write_atomic(NOTE_PATH, &mut SliceSource::new(note.as_bytes()))
            .await
        {
            Ok(()) => {
                self.note = note;
                Ok(())
            }
            Err(error) => Err(SaveFailed {
                failed: SaveMask::PREFS,
                error,
            }),
        }
    }
}
