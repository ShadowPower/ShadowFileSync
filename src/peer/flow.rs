//! Controller-wide budget for file data awaiting receipt. A lane owns a
//! reservation across retries. Closing the lane releases it, including on error.
use super::protocol::{FLAG_EOS, Frame, MsgType, read_frame, write_frame, write_payload};
use crate::{engine::Progress, safety::MutexExt};
use anyhow::{Result, ensure};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

pub const DEFAULT_MIB: u32 = 32;
pub const MIN_MIB: u32 = 4;
pub const MAX_MIB: u32 = 256;
const MIB: usize = 1024 * 1024;
// Each lane can always fit one packed file, including its metadata.
const MIN_WINDOW: usize = MIN_MIB as usize * MIB;
const REQUEST_RECEIPT: u16 = 0x0020;

struct State {
    limit: usize,
    reserved: usize,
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
            }),
            available: Condvar::new(),
        }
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
                return Ok(Reservation {
                    budget: self,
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
}
impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.budget.state.lock_ok().reserved -= self.bytes;
        self.budget.available.notify_all();
    }
}

/// Streaming downloads and large uploads use lightweight receipts on the
/// same ordered TLS connection. Packed uploads already carry commit receipts.
/// A transport receipt never counts as a commit or advances file progress.
pub struct SendWindow {
    limit: usize,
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
            outstanding: 0,
            unreported: 0,
            needed: upper_bound.saturating_sub(u64::from(bytes)),
            receipts: VecDeque::new(),
        })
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
        // Coalesce tiny delta instructions. Full chunks request a
        // receipt immediately so most receipts arrive before demand.
        // Once the tail fits in the window, further acknowledgments
        // cannot unblock the sender and would waste TLS records.
        if self.needed != 0
            && flags & FLAG_EOS == 0
            && (kind != MsgType::DeltaPatchFrame || self.unreported >= 64 * 1024)
        {
            flags |= REQUEST_RECEIPT;
            self.needed = self.needed.saturating_sub(self.unreported as u64);
            self.receipts
                .push_back(std::mem::take(&mut self.unreported));
        }
        write_payload(stream, kind, flags, self.sid, payload, compress)
    }

    fn receive(&mut self, stream: &mut impl Read) -> Result<()> {
        ensure!(!self.receipts.is_empty(), "联机传输窗口无法容纳数据包");
        let ack = read_frame(stream)?;
        ack.check_error()?;
        ensure!(
            ack.msg_type == MsgType::DataAck
                && ack.stream_id == self.sid
                && ack.flags == 0
                && ack.payload.is_empty(),
            "联机数据确认不匹配"
        );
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

pub fn acknowledge(stream: &mut impl Write, frame: &Frame) -> Result<()> {
    if frame.flags & REQUEST_RECEIPT != 0 {
        write_frame(
            stream,
            &Frame {
                msg_type: MsgType::DataAck,
                stream_id: frame.stream_id,
                flags: 0,
                payload: Vec::new(),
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
