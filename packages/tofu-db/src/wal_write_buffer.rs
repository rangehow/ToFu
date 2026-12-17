//! Reconstructible framed WAL writes owned by the existing barrier worker.
//! An enabled buffer queues every frame, also past its byte budget, so no
//! authority holder writes a frame itself; only a disabled buffer or a failed
//! allocation uses the original synchronous write. Never admission/rejection.
//! No durability credit here.
use crate::vfs::VfsFile;
use std::collections::VecDeque;
use std::io::{self, IoSlice};

#[derive(Default, Debug)]
pub(super) struct WriteBuffer {
    pub capacity: usize,
    pub retained_bytes: usize,
    pub peak_bytes: usize,
    pub pending: PendingWrites,
    pub queued_frames: u64,
    pub written_frames: u64,
    pub written_batches: u64,
    pub written_bytes: u64,
    pub write_nanos: u64,
    pub synchronous_fallbacks: u64,
    /// Specifications refuse the next frame as an allocation failure would.
    #[cfg(test)]
    pub refuse_next_for_test: bool,
}
/// A chunk owns one frame or a complete durability group. Capture the
/// totals with the queue so no per-entry counters or second scan are needed.
#[derive(Default, Debug)]
pub(super) struct PendingWrites {
    pub chunks: VecDeque<QueuedWrite>,
    pub frame_count: usize,
    pub bytes: usize,
}
pub(super) struct QueuedWrite {
    pub offset: u64,
    pub bytes: Vec<u8>,
}
impl std::fmt::Debug for QueuedWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QueuedWrite")
            .field("offset", &self.offset)
            .field("bytes", &self.bytes.len())
            .finish()
    }
}
impl WriteBuffer {
    pub fn queue(&mut self, offset: u64, parts: &[IoSlice<'_>], frames: usize) -> io::Result<bool> {
        let bytes = parts
            .iter()
            .try_fold(0usize, |n, p| n.checked_add(p.len()))
            .ok_or_else(|| {
                crate::resource_exhaustion::accounting_overflow(
                    "WAL write buffer accounting overflow",
                )
            })?;
        #[cfg(test)]
        if std::mem::take(&mut self.refuse_next_for_test) {
            self.synchronous_fallbacks += frames as u64;
            return Ok(false);
        }
        // A nonzero budget enables copying and sizes nothing else: a frame
        // past it still queues. The synchronous fallback would be a physical
        // write by the authority holder, and on FUSE that write waits for the
        // inode lock behind the worker's fdatasync (2026-11-13 06:04:53).
        if self.capacity == 0 {
            self.synchronous_fallbacks += frames as u64;
            return Ok(false);
        }
        let mut owned = Vec::new();
        if self.pending.chunks.try_reserve(1).is_err() || owned.try_reserve_exact(bytes).is_err() {
            self.synchronous_fallbacks += frames as u64;
            return Ok(false);
        }
        for part in parts {
            owned.extend_from_slice(part);
        }
        self.pending.chunks.push_back(QueuedWrite {
            offset,
            bytes: owned,
        });
        self.pending.frame_count += frames;
        self.pending.bytes += bytes;
        self.retained_bytes += bytes;
        self.peak_bytes = self.peak_bytes.max(self.retained_bytes);
        self.queued_frames += frames as u64;
        Ok(true)
    }
    pub fn take(&mut self) -> PendingWrites {
        std::mem::take(&mut self.pending)
    }
    pub fn release_counts(
        &mut self,
        bytes: usize,
        frames: usize,
        success: bool,
        batches: usize,
        nanos: u64,
    ) {
        self.retained_bytes -= bytes;
        self.write_nanos = self.write_nanos.saturating_add(nanos);
        if success {
            self.written_frames += frames as u64;
            self.written_batches += batches as u64;
            self.written_bytes += bytes as u64;
        }
    }
}

/// A synchronous fallback (a failed allocation) can leave gaps between queued
/// frames. Only contiguous runs are vectored together; every byte keeps its
/// original offset.
pub(super) fn write_frames(
    file: &mut dyn VfsFile,
    frames: &VecDeque<QueuedWrite>,
) -> io::Result<usize> {
    let mut start = 0;
    let mut batches = 0;
    while start < frames.len() {
        let mut end = start + 1;
        let mut next = frames[start].offset + frames[start].bytes.len() as u64;
        while end < frames.len() && frames[end].offset == next {
            next += frames[end].bytes.len() as u64;
            end += 1;
        }
        let mut buffers = frames
            .iter()
            .skip(start)
            .take(end - start)
            .map(|f| IoSlice::new(&f.bytes))
            .collect::<Vec<_>>();
        file.write_all_vectored_at(frames[start].offset, &mut buffers)?;
        batches += 1;
        start = end;
    }
    Ok(batches)
}
