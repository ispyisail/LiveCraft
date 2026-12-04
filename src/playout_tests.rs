use crate::audio::FRAMES;
use crate::clock::Drift;
use crate::frame::Frame;
use crate::playout::{MARGIN, MOST, Playout};
use crate::sources::{AUDIO_RATE, InputPicture, Ring};
use std::sync::Arc;

fn picture_n(n: u32) -> InputPicture {
    let mut f = Frame::new(8, 8);
    f.data[..4].copy_from_slice(&n.to_le_bytes());
    InputPicture::Rgba(Arc::new(f))
}

fn number(p: &InputPicture) -> u32 {
    let InputPicture::Rgba(f) = p else { panic!("not RGBA") };
    u32::from_le_bytes(f.data[..4].try_into().unwrap())
}

/// A sender at `1 + skew` of our speed whose pictures and sound reach us in
/// lumps 100 to 420 ms apart, the way a network holds them.
struct Feed {
    fps: u32,
    skew: f64,
    next: f64,
    sent: u64,
    pictures: u32,
    seed: u64,
}

impl Feed {
    fn new(fps: u32, skew: f64) -> Self {
        Self { fps, skew, next: 0.5, sent: 0, pictures: 0, seed: 7 }
    }

    fn gap(&mut self) -> f64 {
        self.seed = self.seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        0.1 + (self.seed >> 33) as f64 / (1u64 << 31) as f64 * 0.32
    }

    /// Delivers what the sender made up to our time `now`, when a lump is due.
    fn deliver(&mut self, now: f64, po: &mut Playout, ring: &Ring) -> Option<f64> {
        if now < self.next {
            return None;
        }
        let made = now * (1.0 + self.skew) - 0.01;
        let frames = (made * AUDIO_RATE as f64) as u64;
        ring.push(&vec![0.0; (frames - self.sent) as usize * 2]);
        self.sent = frames;
        po.sound(now, ring.pushed());
        while (self.pictures as f64 / self.fps as f64) <= made {
            po.picture(now, picture_n(self.pictures));
            self.pictures += 1;
        }
        let gap = self.gap();
        self.next = now + gap;
        Some(gap)
    }
}

/// Arrivals `gap` apart for a stretch, the sound and the pictures together.
fn arrive(po: &mut Playout, m: &mut u64, t: &mut f64, secs: f64, gap: f64) {
    let to = *t + secs;
    while *t < to {
        *t += gap;
        *m += (gap * AUDIO_RATE as f64) as u64;
        po.sound(*t, *m);
        po.picture(*t, picture_n(0));
        po.behind(*t, 0);
    }
}

#[test]
fn latency_rises_at_once_with_a_longer_gap_and_falls_slowly() {
    let mut po = Playout::new(30, 0);
    let (mut t, mut m) = (0.0, 0u64);
    arrive(&mut po, &mut m, &mut t, 600.0, 0.02);
    assert!(po.latency() < 0.11, "calm: {}", po.latency());
    arrive(&mut po, &mut m, &mut t, 0.4, 0.42);
    assert!(po.latency() >= 0.42 + MARGIN - 1e-9, "rises at once: {}", po.latency());
    let high = po.latency();
    arrive(&mut po, &mut m, &mut t, 6.0, 0.02);
    assert!(po.latency() > high - 0.03, "kept while the long gap is remembered: {}", po.latency());
    arrive(&mut po, &mut m, &mut t, 34.0, 0.02);
    assert!(po.latency() < high && po.latency() > 0.1, "falls slowly: {}", po.latency());
    arrive(&mut po, &mut m, &mut t, 600.0, 0.02);
    assert!(po.latency() < 0.11, "then settles: {}", po.latency());
    // A gap past the cap does not take it further, and the buffer is a floor.
    arrive(&mut po, &mut m, &mut t, 0.4, 3.0);
    assert!((po.latency() - MOST).abs() < 1e-9, "{}", po.latency());
    assert!(Playout::new(30, 400).latency() >= 0.4);
    assert!(Playout::new(30, 5000).latency() <= MOST);
}

#[test]
fn the_picture_shown_is_the_latest_at_or_before_the_position() {
    let mut po = Playout::new(10, 0);
    let ring = Ring::new(2.5);
    // Picture n is at n / 10 s; the first 3 s all arrive together at t = 3.
    ring.push(&vec![0.0; 3 * AUDIO_RATE * 2]);
    po.sound(3.0, ring.pushed());
    for n in 0..30 {
        po.picture(3.0, picture_n(n));
    }
    let p = po.behind(3.0, 0).unwrap() as f64 / AUDIO_RATE as f64;
    assert!((0.0..3.0).contains(&p), "{p}");
    let shown = number(&po.shown(3.0).unwrap());
    assert!(shown as f64 / 10.0 <= p + 1e-9 && p - shown as f64 / 10.0 < 0.1 + 1e-9, "{shown} at {p}");
    assert!(po.queued() <= 30 - shown as usize, "the ones before it are dropped");
    // A second on it has moved on, never past what has arrived.
    let later = number(&po.shown(4.0).unwrap());
    assert!((shown + 9..=shown + 10).contains(&later) || later == 29, "{shown} then {later}");
    // A restart begins again at zero but keeps the picture on screen.
    po.reset();
    assert_eq!(number(&po.shown(5.0).unwrap()), later);
    assert!(po.behind(5.0, 0).is_none(), "not started until something arrives");
}

#[test]
fn sound_alone_starts_after_a_wait_for_pictures() {
    let mut po = Playout::new(30, 0);
    po.sound(1.0, 48000);
    assert!(po.behind(1.5, 0).is_none(), "waits for the other stream");
    po.sound(3.2, 48000 * 3);
    assert!(po.behind(3.2, 0).is_some(), "then plays without pictures");
    assert!(po.shown(3.2).is_none());
}

/// 300 s of lumps, our clock and the sender's 200 ppm apart either way: the
/// live sender does not make this, a network does.
#[test]
fn lumpy_delivery_is_heard_in_step_without_cuts() {
    for (fps, skew) in [(30, 200e-6), (50, -200e-6), (60, 0.0)] {
        let mut po = Playout::new(fps, 0);
        let ring = Ring::new(2.5);
        let mut drift = Drift::default();
        let mut feed = Feed::new(fps, skew);
        let mut out = vec![0f32; 2 * FRAMES];
        let (mut longest, mut worst, mut speed, mut most_l) = (0f64, 0f64, 0f64, 0f64);
        let (mut cuts, mut holds, mut dry, mut off_by) = (0, 0, 0, 0);
        let (mut last_heard, mut last_t) = (0.0, 0.0);
        for k in 0..15_050 {
            let now = 1.0 + k as f64 * 0.02;
            // A lump arrives when it will, between two blocks of ours.
            while feed.next <= now {
                longest = longest.max(feed.deliver(feed.next, &mut po, &ring).unwrap_or(0.0));
            }
            let behind = po.behind(now, ring.left());
            let take = drift.take_timed(behind, FRAMES);
            let heard = ring.left() as f64 / AUDIO_RATE as f64;
            if now > 30.0 {
                cuts += (take.discard > 0) as u32;
                holds += (take.silence > 0 || take.frames == 0) as u32;
                dry += (ring.queued() < take.frames) as u32;
                let off = behind.unwrap().abs();
                off_by += (off > 960) as u32;
                worst = worst.max(off as f64 / AUDIO_RATE as f64);
                most_l = most_l.max(po.latency());
                if now - last_t >= 1.0 {
                    let seen = number(&po.shown(now).unwrap()) as f64 / fps as f64;
                    assert!(
                        (seen - heard).abs() < 1.0 / fps as f64 + 0.03,
                        "picture {seen} s, sound {heard} s"
                    );
                    speed = speed.max(((heard - last_heard) / (now - last_t) - 1.0).abs());
                    (last_heard, last_t) = (heard, now);
                }
            } else {
                (last_heard, last_t) = (heard, now);
            }
            ring.discard(take.discard);
            drift.play_timed(&take, &mut out, &mut |b| ring.pull(b));
        }
        assert!(longest > 0.4, "lumps up to 420 ms: {longest}");
        assert_eq!((cuts, holds, dry), (0, 0, 0), "{fps} fps: cuts, holds, dry blocks after warm-up");
        assert_eq!(off_by, 0, "{fps} fps: heard within 20 ms of the position, worst {worst}");
        assert!(speed < 0.0015, "{fps} fps: sound speed off by {speed}");
        assert!(most_l <= 0.52 + 1e-9, "{fps} fps: latency {most_l}");
        println!("{fps} fps skew {skew}: worst offset {worst:.4} s, speed {speed:.5}, latency {most_l:.3} s");
    }
}

/// Pictures that arrive faster than the position reaches them do not pile up
/// past the byte cap: the oldest go, the newest stay, the sound is untouched.
#[test]
fn the_queue_stops_at_the_byte_cap_and_drops_the_oldest() {
    let each = picture_n(0).bytes();
    let mut po = Playout::with_cap(30, 0, each * 10);
    let ring = Ring::new(2.5);
    ring.push(&vec![0.0; AUDIO_RATE * 2]);
    po.sound(1.0, ring.pushed());
    // 100 pictures (3.3 s) all at once: far more than the cap.
    for n in 0..100 {
        po.picture(1.0, picture_n(n));
        assert!(po.queued_bytes() <= each * 10, "{} bytes at picture {n}", po.queued_bytes());
    }
    assert!(po.queued() <= 10, "{} pictures", po.queued());
    assert_eq!(po.queued_bytes(), po.queued() * each, "the count follows the queue");
    assert!(po.dropped() > 0, "the cap was reached");
    // What is left is the newest, and `locked` hands back what was let go.
    assert!(po.behind(1.0, 0).is_some(), "the sound position is still there");
    let m = std::sync::Mutex::new(po);
    Playout::locked(&m, |p| p.behind(2.0, 0));
    assert!(m.lock().unwrap().queued() <= 10);
}

/// With room enough nothing is dropped, so the cap leaves a normal latency alone.
#[test]
fn nothing_is_dropped_under_the_cap() {
    let mut po = Playout::new(30, 0);
    let (mut t, mut m) = (0.0, 0u64);
    arrive(&mut po, &mut m, &mut t, 20.0, 0.1);
    assert_eq!(po.dropped(), 0);
}
