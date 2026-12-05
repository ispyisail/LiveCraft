//! Network inputs played by stream time. ffmpeg holds a stream's pictures
//! and its sound back by different, changing amounts, so showing and playing
//! both as they arrive leaves them a fraction of a second apart. Instead each
//! is counted as it arrives (picture `n` is at `n / fps`, sound frame `m` at
//! `m / 48000`, both from the same zero) and a play position `P` runs behind
//! the newest of both by a latency `L`, just above the longest hold-up lately.
//! The picture shown is the one nearest `P` that has arrived (the latest at or
//! before `P + half a frame`); the sound loop keeps the sound it plays at `P`
//! through `Drift`. Showing the latest at or before `P` instead leaves the
//! picture older than the sound by a part of a frame, anything from none to a
//! whole one, fixed for the session, so the sound leads by half a frame on
//! average; the nearest is within half a frame either way, and level with the
//! sound on average.

use crate::frame::Frame;
use crate::sources::AUDIO_RATE;
use std::collections::VecDeque;
use std::sync::Arc;

/// Seconds of arrivals whose longest gap and freshest delivery are remembered.
const WINDOW: usize = 30;
/// Added to the longest gap seen: what lets the next one pass unheard.
pub(crate) const MARGIN: f64 = 0.040;
/// The most behind the newest data `P` is kept: the sound ring holds 2.5 s.
pub(crate) const MOST: f64 = 1.0;
/// Where `L` starts, before any gap has been seen.
const START: f64 = 0.5;
/// How fast `L` is lowered once gaps shrink, in seconds per second: slower
/// than `P` can follow, or `P` falls behind its target and, at `JUMP`, skips
/// to it, which cuts that much sound (0.010 did so every ten seconds). At
/// this pace the latency falls from 1 s to 0.1 s in (1 - 0.1) / 0.0008, about
/// 1125 s: 19 minutes.
const DECAY: f64 = 0.0008;
/// How far `P`'s speed may differ from the clock's when it follows its
/// target, as a fraction: 600 ppm. With what `CATCH` adds it reaches what
/// `Drift` follows for a network input (3 frames a block, about 3100 ppm) at
/// 70 ms from the target, so the sound kept at `P` keeps up with `P`.
const SLEW: f64 = 0.0006;
/// The speed `P` may have beyond `SLEW` once it is further than `NEAR` from
/// its target, per second of distance beyond it: a sender whose clock is a
/// thousandth off is followed with `P` a few tens of milliseconds behind its
/// target, instead of falling behind until `JUMP` skips (and cuts) a tenth of
/// a second of sound.
const CATCH: f64 = 0.05;
/// Seconds from its target within which `P` follows at `SLEW` at most.
const NEAR: f64 = 0.02;
/// Further than this from its target, `P` skips or waits instead of
/// following gently.
const JUMP: f64 = 0.1;
/// Ahead of its target by this much, `P` waits: a longer latency is wanted.
const WAIT: f64 = 0.01;
/// Seconds after a stream begins whose gaps are not counted.
const GRACE: f64 = 3.0;
/// A stream missing this long after the other one began is taken as absent.
const ABSENT: f64 = 2.0;

/// Seconds of pictures kept beyond the latency `L`: room for a lump that
/// arrives at once, which the queue holds without a drop.
pub(crate) const LUMP: f64 = 0.5;
/// Fewest pictures the queue may be held to, whatever the latency and rate.
const MIN_PICTURES: usize = 4;
/// The most bytes of pictures one input's queue ever holds: 1 GiB. At the
/// longest latency (`MOST`, 1 s) plus `LUMP` it is never reached by 1080p at
/// 60 fps (90 pictures of 8.3 MB, 750 MB); only a bigger picture (4K) or a
/// higher rate meets it, as there the memory over several inputs matters more
/// than the lump.
pub(crate) const QUEUE_CEILING: usize = 1 << 30;

/// Seconds on our clock (`clock::now`), the same for every input and for
/// the rest of the program.
pub fn clock() -> f64 {
    crate::clock::now() as f64 / crate::clock::NS as f64
}

/// What one stream's arrivals showed, a second at a time: the freshest
/// delivery (`now - position`, least is freshest) and the longest gap.
struct Stream {
    seen: bool,
    first: f64,
    last: f64,
    pos: f64,
    buckets: [(i64, f64, f64); WINDOW],
}

impl Stream {
    fn new() -> Self {
        Self { seen: false, first: 0.0, last: 0.0, pos: 0.0, buckets: [(i64::MIN, f64::MAX, 0.0); WINDOW] }
    }

    fn note(&mut self, now: f64, pos: f64) {
        // What a stream does as it begins (ffmpeg probing, then a burst) says
        // nothing of how it delivers.
        let gap = if self.seen {
            now - self.last
        } else {
            self.first = now;
            0.0
        };
        let gap = if now - self.first < GRACE { 0.0 } else { gap };
        (self.seen, self.last, self.pos) = (true, now, pos);
        let sec = now.floor() as i64;
        let b = &mut self.buckets[sec.rem_euclid(WINDOW as i64) as usize];
        if b.0 != sec {
            *b = (sec, f64::MAX, 0.0);
        }
        (b.1, b.2) = (b.1.min(now - pos), b.2.max(gap));
    }

    fn recent(&self, now: f64) -> impl Iterator<Item = &(i64, f64, f64)> {
        let from = now.floor() as i64 - WINDOW as i64;
        self.buckets.iter().filter(move |b| b.0 > from)
    }

    /// How far our clock is ahead of this stream's time, at best lately.
    fn offset(&self, now: f64) -> f64 {
        let least = self.recent(now).map(|b| b.1).fold(f64::MAX, f64::min);
        if least == f64::MAX { self.last - self.pos } else { least }
    }

    fn gap(&self, now: f64) -> f64 {
        self.recent(now).map(|b| b.2).fold(0.0, f64::max)
    }
}

pub struct Playout {
    fps: f64,
    /// `L` never goes below this: the input's buffer setting.
    floor: f64,
    v: Stream,
    a: Stream,
    pictures: u64,
    l: f64,
    p: Option<f64>,
    at: f64,
    queue: VecDeque<(f64, Arc<Frame>)>,
    /// Bytes of picture data in `queue`.
    bytes: usize,
    /// The queue is never allowed more than this many bytes (`room`).
    ceiling: usize,
    /// Bytes of the biggest picture seen: what the byte cap is counted in.
    size: usize,
    /// Pictures dropped for the room, in all.
    dropped: u64,
    /// Pictures let go of, to be dropped by whoever called once the lock is
    /// released (`locked`): freeing one is not for a critical section.
    dead: Vec<Arc<Frame>>,
    /// The picture at `P`, kept through a restart of the decoder.
    shown: Option<Arc<Frame>>,
    changes: u64,
    spare: Option<Frame>,
    /// `P` is waiting for a longer latency to come about.
    waiting: bool,
}

impl Playout {
    pub fn new(fps: u32, buffer_ms: u32) -> Self {
        Self::with_cap(fps, buffer_ms, QUEUE_CEILING)
    }

    pub fn with_cap(fps: u32, buffer_ms: u32, ceiling: usize) -> Self {
        let floor = (buffer_ms as f64 / 1000.0).min(MOST);
        Self {
            fps: fps.max(1) as f64,
            floor,
            v: Stream::new(),
            a: Stream::new(),
            pictures: 0,
            l: START.max(floor),
            p: None,
            at: 0.0,
            queue: VecDeque::new(),
            bytes: 0,
            ceiling,
            size: 0,
            dropped: 0,
            dead: Vec::new(),
            shown: None,
            changes: 0,
            spare: None,
            waiting: false,
        }
    }

    /// The decoder was started again: its stream time begins at zero.
    /// The sound ring's counts must be reset with it (`Ring::clear`), or the
    /// sound position is stale.
    pub fn reset(&mut self) {
        let mut dead = std::mem::take(&mut self.dead);
        dead.extend(self.queue.drain(..).map(|q| q.1));
        *self = Self {
            shown: self.shown.take(),
            changes: self.changes,
            dropped: self.dropped,
            dead,
            ..Self::with_cap(self.fps as u32, (self.floor * 1000.0) as u32, self.ceiling)
        };
    }

    /// Runs `f` on the playout under its lock and drops what it let go of
    /// after the lock is released, so the critical section is counters only
    /// and neither side waits on a free.
    pub fn locked<R>(po: &std::sync::Mutex<Self>, f: impl FnOnce(&mut Self) -> R) -> R {
        let (r, dead) = {
            let mut g = po.lock().unwrap();
            let r = f(&mut g);
            (r, std::mem::take(&mut g.dead))
        };
        drop(dead);
        r
    }

    /// The next picture arrived at `now` (seconds). Returns a buffer to reuse.
    pub fn picture(&mut self, now: f64, f: Frame) -> Option<Frame> {
        let at = self.pictures as f64 / self.fps;
        self.pictures += 1;
        self.v.note(now, at);
        self.bytes += f.data.len();
        self.size = self.size.max(f.data.len());
        self.queue.push_back((at, Arc::new(f)));
        self.advance(now);
        self.spare.take()
    }

    /// `frames` of sound in all have arrived by `now`.
    pub fn sound(&mut self, now: f64, frames: u64) {
        self.a.note(now, frames as f64 / AUDIO_RATE as f64);
    }

    /// Most bytes of pictures the queue may hold now: the latency being
    /// held plus `LUMP`, in pictures of the size and rate seen, never fewer
    /// than `MIN_PICTURES` nor more than the ceiling. What is over it has
    /// outrun the position by more than a lump (a burst, or a clock that
    /// misbehaves) and the oldest not yet shown go.
    pub fn room(&self) -> usize {
        let pictures = (((self.l + LUMP) * self.fps).ceil() as usize).max(MIN_PICTURES);
        pictures.saturating_mul(self.size).min(self.ceiling)
    }

    /// The longest latency the room can hold: the queue must span `P..newest`,
    /// that is `L` seconds of pictures and one more, with another to spare.
    /// Beyond it the room loop would drop pictures that are not yet shown,
    /// the picture at `P` would never be reached and the picture would freeze
    /// while the sound plays on, as for 4K at 60 fps (32 pictures, 0.53 s).
    fn most(&self) -> f64 {
        if self.size == 0 {
            return MOST;
        }
        let held = (self.ceiling / self.size).saturating_sub(2).max(1);
        MOST.min(held as f64 / self.fps)
    }

    /// The latency now, in seconds.
    #[cfg(test)]
    pub fn latency(&self) -> f64 {
        self.l
    }

    #[cfg(test)]
    pub fn position(&self) -> Option<f64> {
        self.p
    }

    /// What the controller holds, for a trace in a measuring test.
    #[cfg(test)]
    pub fn trace(&self, now: f64) -> String {
        format!(
            "P {:.3} L {:.3} v: off {:.3} pos {:.3} gap {:.3} a: off {:.3} pos {:.3} gap {:.3} waiting {}",
            self.p.unwrap_or(-1.0),
            self.l,
            self.v.offset(now),
            self.v.pos,
            self.v.gap(now),
            self.a.offset(now),
            self.a.pos,
            self.a.gap(now),
            self.waiting
        )
    }

    /// Pictures waiting, shown one included.
    #[cfg(test)]
    pub fn queued(&self) -> usize {
        self.queue.len()
    }

    /// Pictures dropped for the byte cap so far.
    #[cfg(test)]
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Bytes of pictures waiting.
    #[cfg(test)]
    pub fn queued_bytes(&self) -> usize {
        self.bytes
    }

    /// Changes of the picture shown so far.
    pub fn changes(&mut self, now: f64) -> u64 {
        self.advance(now);
        self.changes
    }

    pub fn shown(&mut self, now: f64) -> Option<Arc<Frame>> {
        self.advance(now);
        self.shown.clone()
    }

    /// How many sound frames the sound still to come is behind where it
    /// should be played, `heard` frames having left the ring since it began.
    /// None while the input has not started.
    #[cfg(test)]
    pub fn behind(&mut self, now: f64, heard: u64) -> Option<i64> {
        self.behind_at(now, 0.0, heard)
    }

    /// As `behind`, for a block made `late` seconds after the time it stands
    /// for: the sound loop catching up after a stall makes several in a row
    /// within a few milliseconds, and each is placed at its own time, `P` then
    /// being `late` earlier, not all of them at the end of the stall.
    pub fn behind_at(&mut self, now: f64, late: f64, heard: u64) -> Option<i64> {
        self.advance(now);
        self.p.map(|p| ((p - late.clamp(0.0, 1.0)) * AUDIO_RATE as f64) as i64 - heard as i64)
    }

    /// How far our clock is ahead of the streams' time, and the newest time
    /// both have reached: None until both have begun, or the one that has not
    /// is taken as absent.
    fn reference(&self, now: f64) -> Option<(f64, f64)> {
        let seen: Vec<&Stream> = [&self.v, &self.a].into_iter().filter(|s| s.seen).collect();
        let first = seen.iter().map(|s| s.first).reduce(f64::min)?;
        if seen.len() < 2 && now - first < ABSENT {
            return None;
        }
        let offset = seen.iter().map(|s| s.offset(now)).fold(f64::MIN, f64::max);
        Some((offset, seen.iter().map(|s| s.pos).fold(f64::MAX, f64::min)))
    }

    fn advance(&mut self, now: f64) {
        let dt = (now - self.at).clamp(0.0, 1.0);
        self.at = now;
        let Some((offset, newest)) = self.reference(now) else { return };
        let most = self.most();
        let want = (self.v.gap(now).max(self.a.gap(now)) + MARGIN).max(self.floor).min(most);
        // Raised a little beyond need: `P` follows a raise only gently, and
        // each small step up would otherwise find it just short again.
        if want > self.l {
            self.l = (want + MARGIN / 2.0).min(most);
        } else if want < self.l - MARGIN {
            self.l = (self.l - DECAY * dt).max(want);
        }
        // What the room holds comes before the buffer setting and the start.
        self.l = self.l.min(most);
        let target = now - offset - self.l;
        let p = match self.p {
            // Far behind what has arrived, as for a sender faster than real time.
            Some(p) if newest - p > self.l + MOST => newest - self.l,
            Some(p) => {
                let err = target - p;
                // A longer latency was asked for: wait until it is there.
                self.waiting = err < -WAIT * 3.0 || (self.waiting && err < -WAIT);
                let to = if err > JUMP {
                    // The start, or a stall that ended: skip to it.
                    target
                } else if self.waiting {
                    p
                } else {
                    let slew = SLEW + (err.abs() - NEAR).max(0.0) * CATCH;
                    p + dt * (1.0 + (err * 0.1).clamp(-slew, slew))
                };
                // Never ahead of what has arrived: it waits for it.
                to.min(newest.max(p))
            }
            None => target.min(newest),
        };
        self.p = Some(p);
        let mut gone = Vec::new();
        // The nearest picture to `P` is the latest at or before a half frame
        // after it (a picture not yet arrived is never in the queue).
        let near = p + 0.5 / self.fps;
        while self.queue.len() > 1 && self.queue[1].0 <= near {
            // Counted out as it goes, or the room loop below still counts it.
            if let Some((_, f)) = self.queue.pop_front() {
                self.bytes -= f.data.len();
                gone.push(f);
            }
        }
        // Over the room: the oldest still to come go too, two always kept.
        let room = self.room();
        while self.queue.len() > 2 && self.bytes > room {
            let Some((_, f)) = self.queue.pop_front() else { break };
            self.bytes -= f.data.len();
            self.dropped += 1;
            self.dead.push(f);
        }
        if let Some(front) = self.queue.front().filter(|q| q.0 <= near)
            && !self.shown.as_ref().is_some_and(|s| Arc::ptr_eq(s, &front.1))
        {
            self.shown = Some(front.1.clone());
            self.changes += 1;
        }
        // Reused only once nothing shows it: the mixer may still hold it.
        for g in gone {
            if self.spare.is_some() {
                self.dead.push(g);
            } else {
                match Arc::try_unwrap(g) {
                    Ok(f) => self.spare = Some(f),
                    Err(g) => self.dead.push(g),
                }
            }
        }
    }
}
