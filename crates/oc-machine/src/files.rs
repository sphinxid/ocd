//! Reading a file across a link (2.4.5 `environment/files.ts` `readAhead`; 2.5.1 caps each read as it is made).

use std::future::Future;

use futures::stream::{self, BoxStream, StreamExt};

/// The largest read: 4 MiB.
pub const REMOTE_CHUNK_BYTES: u64 = 4 * 1024 * 1024;
/// The first read, which goes alone.
pub const FIRST_CHUNK_BYTES: u64 = 256 * 1024;
/// Reads in flight at once after the first.
pub const READS_AHEAD: usize = 3;

/// The largest read `read_ahead` makes: 4 MiB, halved until `READS_AHEAD` of them fit in `in_flight` bytes.
fn largest(in_flight: Option<u64>) -> u64 {
    let mut largest = REMOTE_CHUNK_BYTES;
    if let Some(cap) = in_flight {
        while largest > 1 && largest * READS_AHEAD as u64 > cap {
            largest /= 2;
        }
    }
    largest
}

/// The reads after the first, made one at a time as each is wanted, so the cap is read again for each one (2.5.1).
struct Rest<C> {
    offset: u64,
    end: u64,
    size: u64,
    largest: u64,
    cap: C,
}

impl<C: FnMut() -> u64> Iterator for Rest<C> {
    type Item = (u64, u64);

    fn next(&mut self) -> Option<(u64, u64)> {
        if self.offset >= self.end {
            return None;
        }
        let length = self.size.min((self.cap)().max(1)).min(self.end - self.offset);
        let range = (self.offset, length);
        self.offset += length;
        self.size = (self.size * 2).min(self.largest);
        Some(range)
    }
}

/// The first read and the reads after it, each capped at `cap()` when it is made.
fn plan<C: FnMut() -> u64>(start: u64, length: u64, in_flight: Option<u64>, mut cap: C) -> Option<((u64, u64), Rest<C>)> {
    let end = start.saturating_add(length);
    if end <= start {
        return None;
    }
    let largest = largest(in_flight);
    let first = FIRST_CHUNK_BYTES.min(largest).min(cap().max(1)).min(end - start);
    let rest = Rest { offset: start + first, end, size: (FIRST_CHUNK_BYTES * 2).min(largest), largest, cap };
    Some(((start, first), rest))
}

/// The reads `read_ahead` makes for `length` bytes from `start`: the first small, each next doubling up to the largest,
/// halved until `READS_AHEAD` of them fit in `in_flight` bytes.
pub fn ranges(start: u64, length: u64, in_flight: Option<u64>) -> Vec<(u64, u64)> {
    match plan(start, length, in_flight, || REMOTE_CHUNK_BYTES) {
        None => Vec::new(),
        Some((first, rest)) => std::iter::once(first).chain(rest).collect(),
    }
}

/// `readAhead`: the first read goes alone, so the first bytes go out after one round trip; the rest have up to
/// `READS_AHEAD` in flight, emitted in order. Ends at the first short read or the first failure.
pub fn read_ahead<F, Fut, E>(start: u64, length: u64, in_flight: Option<u64>, read: F) -> BoxStream<'static, Result<Vec<u8>, E>>
where
    F: Fn(u64, u64) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Vec<u8>, E>> + Send + 'static,
    E: Send + 'static,
{
    read_ahead_capped(start, length, in_flight, || REMOTE_CHUNK_BYTES, read)
}

/// [`read_ahead`] with each read also capped at what `cap` says when that read is made (2.5.1 `readAhead`'s
/// `chunkBytes`), so a transfer whose chunk size changes part way takes the new size from its next read. A `length`
/// of `u64::MAX` reads to the end of the file.
pub fn read_ahead_capped<C, F, Fut, E>(start: u64, length: u64, in_flight: Option<u64>, cap: C, read: F) -> BoxStream<'static, Result<Vec<u8>, E>>
where
    C: FnMut() -> u64 + Send + 'static,
    F: Fn(u64, u64) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Vec<u8>, E>> + Send + 'static,
    E: Send + 'static,
{
    let Some((first, rest)) = plan(start, length, in_flight, cap) else { return stream::empty().boxed() };
    let read = std::sync::Arc::new(read);
    let one = {
        let read = read.clone();
        move |(offset, length): (u64, u64)| {
            let pending = read(offset, length);
            async move { pending.await.map(|bytes| (bytes.len() < length as usize, bytes)) }
        }
    };
    stream::once((one.clone())(first))
        .chain(stream::iter(rest).map(one).buffered(READS_AHEAD))
        .scan(false, |ended, item| {
            if *ended {
                return futures::future::ready(None);
            }
            *ended = !matches!(item, Ok((false, _)));
            futures::future::ready(Some(item.map(|(_, bytes)| bytes)))
        })
        .filter(|item| futures::future::ready(!matches!(item, Ok(bytes) if bytes.is_empty())))
        .boxed()
}
