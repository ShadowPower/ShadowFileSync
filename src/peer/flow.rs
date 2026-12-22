//! Controller-wide budget for file data awaiting receipt. A lane owns a
//! reservation across retries. Closing the lane releases it, including on error.
use super::protocol::{FLAG_EOS, Frame, MsgType, read_frame, write_frame, write_payload};
use crate::{engine::Progress, safety::MutexExt};
use anyhow::{Result, ensure};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

pub const DEFAULT_MIB: u32 = 256;
pub const MIN_MIB: u32 = 4;
pub const MAX_MIB: u32 = 1024;
const MIB: usize = 1024 * 1024;
// Each lane can always fit one small file, including its metadata.
const MIN_WINDOW: usize = MIN_MIB as usize * MIB;
pub(super) const REQUEST_RECEIPT: u16 = 0x0020;

struct State {
    limit: usize,
    reserved: usize,
    active: usize,
    releases: u64,
}

pub struct Budget {
    state: Mutex<State>,
    available: Condvar,
}

impl Budget {
    pub fn new(mib: u32) -> Self {
        Self {
            state: Mutex::new(State {
                limit: mib.clamp(MIN_MIB, MAX_MIB) as usize * MIB,
                reserved: 0,
                active: 0,
                releases: 0,
            }),
            available: Condvar::new(),
        }
    }

    #[cfg(test)]
    pub fn reserved_bytes(&self) -> usize {
        self.state.lock_ok().reserved
    }

    pub fn max_lanes(&self) -> usize {
        self.state.lock_ok().limit / MIN_WINDOW
    }

    pub fn resize(&self, mib: u32) {
        self.state.lock_ok().limit = mib.clamp(MIN_MIB, MAX_MIB) as usize * MIB;
        self.available.notify_all();
    }

    pub fn reserve(&self, lanes: usize, p: &Progress) -> Result<Reservation<'_>> {
        loop {
            p.check()?;
            let mut state = self.state.lock_ok();
            let free = state.limit.saturating_sub(state.reserved);
            if free >= MIN_WINDOW {
                let bytes = (state.limit / lanes.max(1)).max(MIN_WINDOW).min(free);
                state.reserved += bytes;
                state.active += 1;
                return Ok(Reservation {
                    budget: self,
                    releases: state.releases,
                    bytes,
                });
            }
            // Recheck cancellation, lock loss and pause without holding the mutex.
            drop(
                self.available
                    .wait_timeout(state, Duration::from_millis(100)),
            );
        }
    }
}

pub struct Reservation<'a> {
    budget: &'a Budget,
    pub bytes: usize,
    releases: u64,
}
impl Reservation<'_> {
    /// Reuse credits returned by faster siblings without waiting for them.
    /// Leave room for another worker to pick up the next file. An active
    /// stream never shrinks below bytes it has already sent.
    pub fn grow(&mut self) -> Option<usize> {
        let mut state = self.budget.state.lock_ok();
        if self.releases == state.releases {
            return None;
        }
        self.releases = state.releases;
        let share = state.limit.saturating_sub(MIN_WINDOW) / state.active;
        let extra = share
            .saturating_sub(self.bytes)
            .min(state.limit.saturating_sub(state.reserved));
        if extra == 0 {
            return None;
        }
        state.reserved += extra;
        self.bytes += extra;
        Some(self.bytes)
    }
}
impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        let mut state = self.budget.state.lock_ok();
        state.reserved -= self.bytes;
        state.active -= 1;
        state.releases = state.releases.wrapping_add(1);
        drop(state);
        self.budget.available.notify_all();
    }
}

/// Streaming downloads and large uploads use lightweight receipts on the
/// same ordered TLS connection. Small-file uploads already carry commit receipts.
/// A transport receipt never counts as a commit or advances file progress.
pub struct SendWindow {
    limit: usize,
    controller_owned: bool,
    outstanding: usize,
    unreported: usize,
    needed: u64,
    receipts: VecDeque<usize>,
    sid: u32,
}

impl SendWindow {
    pub fn new(sid: u32, bytes: u32, upper_bound: u64) -> Result<Self> {
        let limit = bytes as usize;
        ensure!(
            (MIN_WINDOW..=MAX_MIB as usize * MIB).contains(&limit),
            "联机传输窗口大小无效"
        );
        Ok(Self {
            limit,
            sid,
            controller_owned: true,
            outstanding: 0,
            unreported: 0,
            needed: upper_bound.saturating_sub(u64::from(bytes)),
            receipts: VecDeque::new(),
        })
    }

    pub fn download(sid: u32, bytes: u32, upper_bound: u64) -> Result<Self> {
        let mut window = Self::new(sid, bytes, upper_bound)?;
        window.controller_owned = false;
        Ok(window)
    }

    pub fn grow(&mut self, bytes: usize) -> Result<()> {
        ensure!(
            (self.limit..=MAX_MIB as usize * MIB).contains(&bytes),
            "联机传输窗口大小无效"
        );
        self.needed = self.needed.saturating_sub((bytes - self.limit) as u64);
        self.limit = bytes;
        Ok(())
    }

    pub fn send(
        &mut self,
        stream: &mut (impl Read + Write),
        kind: MsgType,
        mut flags: u16,
        payload: &[u8],
        compress: bool,
    ) -> Result<()> {
        ensure!(payload.len() <= self.limit, "联机数据包超出传输窗口");
        while self.outstanding + payload.len() > self.limit {
            self.receive(stream)?;
        }
        self.outstanding += payload.len();
        self.unreported += payload.len();
        // Coalesce tiny delta instructions and small-file streams so receipts
        // never fragment TLS coalescing. Once the tail fits in the window,
        // further acknowledgments cannot unblock the sender.
        let receipt_stride = match kind {
            MsgType::DeltaPatchFrame => 64 * 1024,
            MsgType::SmallFile => (self.limit / 8).clamp(256 * 1024, 2 * 1024 * 1024),
            _ => 0,
        };
        if self.needed != 0 && flags & FLAG_EOS == 0 && self.unreported >= receipt_stride {
            flags |= REQUEST_RECEIPT;
            self.needed = self.needed.saturating_sub(self.unreported as u64);
            self.receipts
                .push_back(std::mem::take(&mut self.unreported));
        }
        if kind == MsgType::SmallFile && flags & FLAG_EOS == 0 {
            super::protocol::queue_payload(stream, kind, flags, self.sid, payload, compress)
        } else {
            write_payload(stream, kind, flags, self.sid, payload, compress)
        }
    }

    fn receive(&mut self, stream: &mut impl Read) -> Result<()> {
        ensure!(!self.receipts.is_empty(), "联机传输窗口无法容纳数据包");
        let ack = read_frame(stream)?;
        ack.check_error()?;
        ensure!(
            ack.msg_type == MsgType::DataAck
                && ack.stream_id == self.sid
                && ack.flags == 0
                && (ack.payload.is_empty() || !self.controller_owned && ack.payload.len() == 4),
            "联机数据确认不匹配"
        );
        if !ack.payload.is_empty() {
            self.grow(u32::from_le_bytes(ack.payload.try_into().unwrap()) as usize)?;
        }
        self.outstanding -= self.receipts.pop_front().unwrap();
        Ok(())
    }

    /// Send the final data/commit frame first. Draining then overlaps the
    /// final round trip and keeps a pooled connection aligned for reuse.
    pub fn finish(&mut self, stream: &mut impl Read) -> Result<()> {
        while !self.receipts.is_empty() {
            self.receive(stream)?;
        }
        Ok(())
    }
}

pub fn acknowledge(
    stream: &mut impl Write,
    frame: &Frame,
    reservation: Option<&mut Reservation<'_>>,
) -> Result<()> {
    if frame.flags & REQUEST_RECEIPT != 0 {
        write_frame(
            stream,
            &Frame {
                msg_type: MsgType::DataAck,
                stream_id: frame.stream_id,
                flags: 0,
                // Piggyback extra receive credits on an existing receipt.
                payload: reservation
                    .and_then(Reservation::grow)
                    .map(|n| (n as u32).to_le_bytes().to_vec())
                    .unwrap_or_default(),
            },
            false,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering::Relaxed;

    #[test]
    fn shared_budget_honors_resize_release_and_cancellation() {
        let p = Progress::default();
        let budget = Budget::new(12);
        let first = budget.reserve(2, &p).unwrap();
        let second = budget.reserve(2, &p).unwrap();
        assert_eq!(first.bytes + second.bytes, 12 * MIB);
        budget.resize(1);
        drop(first);
        assert_eq!(budget.max_lanes(), 1);
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| budget.reserve(1, &p));
            std::thread::sleep(Duration::from_millis(20));
            p.cancel.store(true, Relaxed);
            assert!(waiter.join().unwrap().is_err());
        });
        drop(second);
        p.cancel.store(false, Relaxed);
        assert_eq!(budget.reserve(1, &p).unwrap().bytes, MIN_WINDOW);
        assert_eq!(budget.state.lock_ok().reserved, 0);
        budget.resize(u32::MAX);
        assert_eq!(budget.reserve(1, &p).unwrap().bytes, MAX_MIB as usize * MIB);
    }

    #[test]
    fn tail_of_mixed_workload_reclaims_idle_lanes_without_an_extra_round_trip() {
        let p = Progress::default();
        let budget = Budget::new(32);
        let mut first = budget.reserve(2, &p).unwrap();
        let second = budget.reserve(2, &p).unwrap();
        assert_eq!(first.grow(), None);
        drop(second);
        let mut reply = Vec::new();
        let request = Frame {
            msg_type: MsgType::FileDataChunk,
            stream_id: 1,
            flags: REQUEST_RECEIPT,
            payload: Vec::new(),
        };
        acknowledge(&mut reply, &request, Some(&mut first)).unwrap();
        assert_eq!(first.bytes, 28 * MIB);
        let mut window = SendWindow::download(1, 16 * MIB as u32, 64 * MIB as u64).unwrap();
        window.receipts.push_back(0);
        window.receive(&mut reply.as_slice()).unwrap();
        assert_eq!(window.limit, first.bytes);
        let next = budget.reserve(1, &p).unwrap();
        assert_eq!(first.bytes + next.bytes, 32 * MIB);
        budget.resize(4);
        drop(next);
        assert_eq!(first.grow(), None);
        assert!(window.grow(MAX_MIB as usize * MIB + 1).is_err());
    }

    #[test]
    fn window_counts_uncompressed_chunks_and_rejects_wrong_receipts() {
        struct Channel(std::io::Cursor<Vec<u8>>);
        impl Read for Channel {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                self.0.read(b)
            }
        }
        impl Write for Channel {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut replies = Vec::new();
        for sid in [42, 99] {
            write_payload(&mut replies, MsgType::DataAck, 0, sid, &[], false).unwrap();
        }
        let mut channel = Channel(std::io::Cursor::new(replies));
        let mut window = SendWindow::new(42, MIN_WINDOW as u32, (6 * MIB) as u64).unwrap();
        let payload = vec![0; MIB];
        for _ in 0..4 {
            window
                .send(&mut channel, MsgType::FileDataChunk, 0, &payload, true)
                .unwrap();
        }
        assert_eq!(channel.0.position(), 0);
        window
            .send(&mut channel, MsgType::FileDataChunk, 0, &payload, true)
            .unwrap();
        assert_eq!(window.outstanding, MIN_WINDOW);
        assert_eq!(window.receipts.len(), 1);
        assert_eq!(
            channel.0.position(),
            super::super::protocol::HEADER_LEN as u64
        );
        assert!(window.finish(&mut channel).is_err());
    }
}
