//! The picture thread. Each tick it works out what should be on screen and
//! recomposes only if something in it changed, so a still desk costs nothing.

use crate::canvas::{Canvas, Cpu, Painter, Pic, processed};
use crate::clock::{self, Pace};
use crate::delay;
use crate::engine::*;
use crate::frame::Frame;
use crate::gpu;
use crate::model::*;
use crate::nv12::{self, Nv12};
use crate::output::Encoder;
use crate::outsize;
use crate::sets;
use crate::sources::{InputPicture, InputRt};
use crate::text;
use crate::transitions;
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

const MAX_DEPTH: u8 = 3;
/// What a tick may spend on input cards, besides the one it always makes.
const THUMB_BUDGET: Duration = Duration::from_millis(2);

enum Base {
    One(Option<u64>),
    Mix { from: Option<u64>, to: Option<u64>, kind: TransKind, t: f32 },
}

struct OverlayDraw {
    id: u64,
    t: f32,
    cfg: OverlayCfg,
}

struct Plan {
    snap: Arc<Snapshot>,
    base: Base,
    stinger: Option<(u64, bool)>,
    overlays: Vec<OverlayDraw>,
    ftb: f32,
    preview: Option<u64>,
    fades: HashMap<u64, (Option<u64>, f32)>,
    /// Virtual set cameras part way through a move.
    set_views: HashMap<u64, SetView>,
    /// Every input someone can see or hear right now, however deep.
    showing: HashSet<u64>,
    /// Each Video Delay as it runs, in the order to feed them.
    delays: Vec<delay::Run>,
}

impl State {
    fn plan(&mut self, now: Instant, watched: Vec<u64>) -> Plan {
        let mut stinger = None;
        let base = if let Some(tr) = self.trans {
            let t = now.saturating_duration_since(tr.started).as_secs_f32() * 1000.0 / tr.ms as f32;
            let t = t.min(1.0);
            // The stinger keeps the settings it started with.
            if let Some(cfg) = tr.stinger {
                stinger = cfg.input.map(|id| (id, cfg.under_overlays));
                let cut = cfg.cut_ms as f32 / cfg.duration_ms.max(1) as f32;
                Base::One(if t < cut { tr.from } else { tr.to })
            } else {
                Base::Mix { from: tr.from, to: tr.to, kind: tr.kind, t }
            }
        } else if self.tbar > 0.0 {
            Base::Mix {
                from: self.project.program,
                to: self.project.preview,
                kind: self.project.trans[0].kind,
                t: self.tbar,
            }
        } else {
            Base::One(self.project.program)
        };
        let overlays = (0..OVERLAYS)
            .filter_map(|i| {
                let id = self.overlay_shown[i]?;
                (self.overlay_t[i] > 0.0).then_some(OverlayDraw {
                    id,
                    t: self.overlay_t[i],
                    cfg: self.project.overlay_cfg[i],
                })
            })
            .collect();
        let fades = self
            .mix_fades
            .iter()
            .map(|(id, f)| {
                let t = now.saturating_duration_since(f.started).as_secs_f32() * 1000.0 / f.ms as f32;
                (*id, (f.from, t.min(1.0)))
            })
            .collect();
        let set_views =
            self.set_moves.keys().filter_map(|id| Some((*id, self.set_view(*id, now)?))).collect();
        let mut seen = self.on_air();
        seen.extend(self.project.preview);
        seen.extend(watched);
        seen.extend(self.delay_sources());
        let showing = self.with_layers(seen);
        Plan {
            showing,
            delays: delays_to_run(&self.project),
            snap: self.snapshot(),
            base,
            stinger,
            overlays,
            ftb: self.ftb_level,
            preview: self.project.preview,
            fades,
            set_views,
        }
    }
}

struct Memo<T> {
    sig: u64,
    pic: Option<T>,
}

/// Finished pictures of one painter, reused until their fingerprint changes.
struct Pictures<P: Painter> {
    memo: HashMap<u64, Memo<Pic<P>>>,
    /// Built-in set decors, by look, back or front, and size.
    looks: HashMap<(SetLook, bool, usize, usize), Pic<P>>,
}

impl<P: Painter> Default for Pictures<P> {
    fn default() -> Self {
        Self { memo: HashMap::new(), looks: HashMap::new() }
    }
}

/// Composing on the graphics card, and the output picture on its way back.
struct OnGpu {
    painter: gpu::Painter,
    pics: Pictures<gpu::Painter>,
    program: Option<gpu::Readback>,
    /// The picture on its way back brings its NV12 planes at these sizes.
    program_sizes: Vec<(usize, usize)>,
}

#[derive(Default)]
struct Mixer {
    pool: Vec<Arc<Frame>>,
    /// The program in NV12 for the encoders, made once for each picture and
    /// each size asked: outputs of one size share it.
    nv12: HashMap<(usize, usize), (Arc<Frame>, Arc<Nv12>)>,
    nv12_pool: Vec<Arc<Nv12>>,
    /// The program scaled for the outputs that are not made at its size,
    /// once for each picture and size.
    scaled: HashMap<(usize, usize), (Arc<Frame>, Arc<Frame>)>,
    /// An input's picture scaled for an SRT, multi or ending encoder of
    /// another size, once for each picture and size, whichever outputs ask:
    /// the picture it came from (held, so that its address is its own), the
    /// scaled one, and whether this tick asked for it.
    fitted: HashMap<(usize, (usize, usize)), (Arc<Frame>, Arc<Frame>, bool)>,
    last_sig: u64,
    cpu: Cpu,
    pics: Pictures<Cpu>,
    /// Set while the graphics card composes; the processor does otherwise.
    gpu: Option<Box<OnGpu>>,
    /// The card could not be used: not asked again until the setting changes.
    gpu_refused: bool,
    /// Why the card was left during the last tick, to be said at the next.
    gpu_lost: Option<String>,
    /// The card was left with the output on its way back.
    program_owed: bool,
    /// Card-sized pictures, which never touch the full-size compositing.
    small: HashMap<u64, Memo<Arc<Frame>>>,
    preview_sig: u64,
    route_sig: [u64; ROUTES],
    thumb_sig: HashMap<u64, u64>,
    /// Where the round of input cards stopped, how many of the round are
    /// still to do, and how many ticks must pass before the next round may
    /// start: see `update_thumbs`.
    thumb_next: usize,
    thumb_left: usize,
    thumb_wait: usize,
    completions: HashMap<u64, u64>,
    positions: HashMap<u64, u64>,
    /// What each Video Delay keeps of its source, by input.
    delays: HashMap<u64, delay::Pictures>,
    /// The project those pictures belong to, counted as the engine does.
    project: u64,
}

struct Ctx<'a> {
    plan: &'a Plan,
    rts: &'a HashMap<u64, Arc<InputRt>>,
}

/// Fingerprint of everything an input's picture depends on.
fn sig(id: u64, c: &Ctx, depth: u8) -> u64 {
    let mut h = DefaultHasher::new();
    id.hash(&mut h);
    if depth > MAX_DEPTH {
        return h.finish();
    }
    c.plan.snap.version.hash(&mut h);
    c.rts.get(&id).map_or(0, |r| r.seq()).hash(&mut h);
    let Some(input) = c.plan.snap.inputs.get(&id) else { return h.finish() };
    for l in input.layers.iter().filter(|l| l.visible) {
        sig(l.input, c, depth + 1).hash(&mut h);
    }
    if let Kind::Mix { output, .. } = input.kind {
        output.map(|o| sig(o, c, depth + 1)).hash(&mut h);
        if let Some((from, t)) = c.plan.fades.get(&id) {
            from.map(|o| sig(o, c, depth + 1)).hash(&mut h);
            t.to_bits().hash(&mut h);
        }
    }
    if let Kind::VirtualSet { background, foreground, .. } = input.kind {
        for part in [background, foreground].into_iter().flatten() {
            sig(part, c, depth + 1).hash(&mut h);
        }
        if let Some(v) = c.plan.set_views.get(&id) {
            [v.zoom, v.x, v.y].map(f32::to_bits).hash(&mut h);
        }
    }
    if let Some(fill) = input.key.fill_input.filter(|_| input.key.mode == KeyMode::Fill) {
        sig(fill, c, depth + 1).hash(&mut h);
    }
    h.finish()
}

fn opt_sig(id: Option<u64>, c: &Ctx) -> u64 {
    id.map_or(0, |i| sig(i, c, 0))
}

impl Mixer {
    /// A retired buffer nobody reads any more, else a fresh one.
    fn take_buffer(&mut self, w: usize, h: usize) -> Frame {
        self.pool.retain(|a| a.w == w && a.h == h);
        if self.pool.len() > 12 {
            self.pool.remove(0);
        }
        self.pool
            .iter()
            .position(|a| Arc::strong_count(a) == 1)
            .and_then(|i| Arc::try_unwrap(self.pool.swap_remove(i)).ok())
            .unwrap_or_else(|| Frame::new(w, h))
    }

    /// Closed inputs must not keep their last pictures in memory.
    fn forget_closed(&mut self, snap: &Snapshot) {
        let open = |id: &u64| snap.inputs.contains_key(id);
        self.pics.memo.retain(|id, _| open(id));
        if let Some(g) = &mut self.gpu {
            g.pics.memo.retain(|id, _| open(id));
        }
        self.small.retain(|id, _| open(id));
        self.thumb_sig.retain(|id, _| open(id));
        self.completions.retain(|id, _| open(id));
        self.positions.retain(|id, _| open(id));
    }

    /// Moves composing to or from the graphics card. Everything is composed
    /// again on the new side, so nothing stale carries over. `open` gives the
    /// card once it is ready, `None` before.
    fn choose_painter(
        &mut self,
        wanted: bool,
        open: impl FnOnce() -> Option<Result<gpu::Painter, String>>,
    ) -> Option<Compositor> {
        self.leave_failed_card();
        if let Some(why) = self.gpu_lost.take() {
            return Some(Compositor::Cpu(why));
        }
        if !wanted {
            self.gpu_refused = false;
            if self.gpu.take().is_some() {
                self.last_sig = 0;
                self.preview_sig = 0;
            }
            return Some(Compositor::Cpu(t!("mixer.cpu_chosen").into()));
        }
        if self.gpu.is_some() || self.gpu_refused {
            return None;
        }
        // Opening the card takes up to a second: the processor composes
        // meanwhile, so the picture never waits for it.
        match open() {
            None => Some(Compositor::Starting),
            Some(Ok(painter)) => {
                self.last_sig = 0;
                self.preview_sig = 0;
                let name = painter.adapter_name().to_string();
                self.gpu = Some(Box::new(OnGpu {
                    painter,
                    pics: Pictures::default(),
                    program: None,
                    program_sizes: Vec::new(),
                }));
                Some(Compositor::Gpu(name))
            }
            Some(Err(why)) => {
                self.gpu_refused = true;
                Some(Compositor::Cpu(why))
            }
        }
    }

    /// Leaves a card that has been given up, at once: what is still to be
    /// made in this tick is made by the processor, and the next tick says why.
    fn leave_failed_card(&mut self) -> bool {
        let Some(why) = self.gpu.as_ref().and_then(|g| g.painter.failed()) else { return false };
        self.program_owed |= self.gpu.take().is_some_and(|g| g.program.is_some());
        self.gpu_refused = true;
        self.gpu_lost = Some(why);
        self.last_sig = 0;
        self.preview_sig = 0;
        true
    }

    /// The input's finished picture as a frame in memory, wherever it was made.
    fn picture(&mut self, id: u64, c: &Ctx, depth: u8) -> Option<Arc<Frame>> {
        if let Some(g) = &mut self.gpu {
            let pic = g.pics.picture(&mut g.painter, id, c, depth);
            let frame = pic.map(|p| g.painter.frame(&p));
            if !self.leave_failed_card() {
                return frame;
            }
        }
        self.pics.picture(&mut self.cpu, id, c, depth)
    }

    /// Composes the output picture. From the processor it is ready at once;
    /// from the graphics card it comes back with `collect_program`, its copy
    /// running meanwhile.
    ///
    /// `sizes` are those the program is wanted in as NV12, each made on the
    /// card in the same batch; one that `nv12::fits` not is left to ffmpeg.
    fn compose_program(&mut self, c: &Ctx, sizes: &[(usize, usize)]) -> Option<Frame> {
        let (w, h) = (c.plan.snap.w, c.plan.snap.h);
        if let Some(g) = &mut self.gpu {
            let mut out = g.painter.canvas(w, h);
            g.pics.compose(&mut g.painter, c, &mut out);
            g.program_sizes = sizes.iter().copied().filter(|s| nv12::fits(s.0, s.1)).collect();
            g.program = Some(if g.program_sizes.is_empty() {
                g.painter.start_readback(out)
            } else {
                g.painter.start_readback_nv12(out, &g.program_sizes)
            });
            return None;
        }
        let mut out = self.take_buffer(w, h);
        self.pics.compose(&mut self.cpu, c, &mut out);
        Some(out)
    }

    /// The output picture back from the card. Had the card been left on the
    /// way, the processor composes it again at once.
    fn collect_program(&mut self, c: &Ctx) -> Option<(Frame, Vec<Nv12>)> {
        let back = self.gpu.as_mut().and_then(|g| g.program.take());
        if back.is_none() && !std::mem::take(&mut self.program_owed) {
            return None;
        }
        let (w, h) = (c.plan.snap.w, c.plan.snap.h);
        let mut out = self.take_buffer(w, h);
        let mut nv = Vec::new();
        let sizes = match &self.gpu {
            Some(g) if back.is_some() => g.program_sizes.clone(),
            _ => Vec::new(),
        };
        let mut spare: Vec<Nv12> = sizes.iter().map(|s| self.take_nv12(s.0, s.1)).collect();
        if let (Some(back), Some(g)) = (back, &mut self.gpu) {
            if spare.is_empty() {
                g.painter.finish_readback(back, &mut out);
            } else {
                g.painter.finish_readback_nv12(back, &mut out, &mut spare);
                nv = std::mem::take(&mut spare);
            }
        }
        if self.gpu.is_none() || self.leave_failed_card() {
            self.program_owed = false;
            self.pics.compose(&mut self.cpu, c, &mut out);
            nv.clear();
        }
        Some((out, nv))
    }

    /// The program as NV12 at `size`, from the card when it came with the
    /// picture, else made here, once for each picture and size.
    fn nv12_at(&mut self, out: &Arc<Frame>, size: (usize, usize)) -> Option<Arc<Nv12>> {
        if !nv12::fits(size.0, size.1) {
            return None;
        }
        if let Some((from, n)) = self.nv12.get(&size)
            && Arc::ptr_eq(from, out)
        {
            return Some(n.clone());
        }
        let mut n = self.take_nv12(size.0, size.1);
        let scaled = self.frame_at(out, size);
        Nv12::from_rgba(&scaled, &mut n);
        let n = Arc::new(n);
        self.keep_nv12(out.clone(), n.clone());
        Some(n)
    }

    /// The program as a picture of `size`, scaled once for each picture.
    fn frame_at(&mut self, out: &Arc<Frame>, size: (usize, usize)) -> Arc<Frame> {
        if (out.w, out.h) == size {
            return out.clone();
        }
        if let Some((from, f)) = self.scaled.get(&size)
            && Arc::ptr_eq(from, out)
        {
            return f.clone();
        }
        let f = Arc::new(outsize::scale(out, size.0, size.1));
        self.scaled.insert(size, (out.clone(), f.clone()));
        f
    }

    /// `f` at `size`, scaled once for each picture however many outputs ask.
    fn fit(&mut self, f: Arc<Frame>, size: (usize, usize)) -> Arc<Frame> {
        if (f.w, f.h) == size {
            return f;
        }
        let key = (Arc::as_ptr(&f) as usize, size);
        let entry = self.fitted.entry(key).or_insert_with(|| {
            let scaled = Arc::new(outsize::scale(&f, size.0, size.1));
            (f, scaled, false)
        });
        entry.2 = true;
        entry.1.clone()
    }

    /// Lets go of the pictures nobody asked for in this tick, and readies the
    /// rest for the next: a still picture is not scaled again.
    fn forget_unused_fits(&mut self) {
        self.fitted.retain(|_, (_, _, used)| std::mem::take(used));
    }

    /// Lets go of what was made from programs that are no more.
    fn forget_old_programs(&mut self, current: &Arc<Frame>) {
        self.scaled.retain(|_, (from, _)| Arc::ptr_eq(from, current));
        let gone: Vec<_> = self.nv12.extract_if(|_, (from, _)| !Arc::ptr_eq(from, current)).collect();
        self.nv12_pool.extend(gone.into_iter().map(|(_, (_, n))| n));
        self.nv12_pool.truncate(8);
    }

    /// A retired NV12 picture nobody reads any more, else a fresh one.
    fn take_nv12(&mut self, w: usize, h: usize) -> Nv12 {
        let wanted = |a: &Arc<Nv12>| (a.w, a.h) == (w, h);
        let sizes: Vec<_> = self.nv12.keys().copied().collect();
        self.nv12_pool.retain(|a| wanted(a) || sizes.contains(&(a.w, a.h)));
        self.nv12_pool
            .iter()
            .position(|a| wanted(a) && Arc::strong_count(a) == 1)
            .and_then(|i| Arc::try_unwrap(self.nv12_pool.swap_remove(i)).ok())
            .unwrap_or_else(|| Nv12::new(w, h))
    }

    fn keep_nv12(&mut self, from: Arc<Frame>, n: Arc<Nv12>) {
        if let Some((_, old)) = self.nv12.insert((n.w, n.h), (from, n)) {
            self.nv12_pool.push(old);
        }
        self.nv12_pool.truncate(8);
    }

    /// Gives each Video Delay its source's finished picture for the tick
    /// stamped `at`, and shows on the delay's input what it gives back.
    fn run_delays(&mut self, c: &Ctx, at: u64) {
        let delays = &c.plan.delays;
        if delays.is_empty() && self.delays.is_empty() {
            return;
        }
        let (w, h, fps) = (c.plan.snap.w, c.plan.snap.h, c.plan.snap.fps);
        let period = clock::NS / fps.max(1) as u64;
        let mut let_go = Vec::new();
        self.delays.retain(|id, kept| {
            let open = delays.iter().any(|d| d.id == *id);
            if !open {
                kept.fit(0, 0, &mut let_go);
            }
            open
        });
        for run in delays {
            let shown = run.source.and_then(|s| self.picture(s, c, 0));
            let kept = self.delays.entry(run.id).or_default();
            kept.fit(w, h, &mut let_go);
            let out = kept.step(at, shown, delay::nanos(run.ms), period, run.pictures, &mut let_go);
            if let Some(rt) = c.rts.get(&run.id) {
                rt.show(out);
            }
        }
        delay::free_later(let_go);
    }

    /// Another project opened: its delays have numbers the last one's had,
    /// and must not show their pictures.
    fn follow_project(&mut self, project: u64) {
        if project != self.project {
            self.project = project;
            let mut let_go = Vec::new();
            self.delays.drain().for_each(|(_, mut kept)| kept.fit(0, 0, &mut let_go));
            delay::free_later(let_go);
        }
    }

    /// An input as its card shows it, made at card size: a scene off air costs
    /// a few thousand pixels instead of being composed in full six times a
    /// second for a picture a few centimetres wide.
    fn small_picture(&mut self, id: u64, c: &Ctx, depth: u8, size: (usize, usize)) -> Option<Arc<Frame>> {
        if depth > MAX_DEPTH {
            return None;
        }
        let sig = sig(id, c, depth);
        if let Some(m) = self.small.get(&id)
            && m.sig == sig
        {
            return m.pic.clone();
        }
        let pic = self.render_small(id, c, depth, size);
        self.small.insert(id, Memo { sig, pic: pic.clone() });
        pic
    }

    /// A virtual set at card size, made from card-size pictures.
    fn small_set_picture(&mut self, id: u64, c: &Ctx, depth: u8, size: (usize, usize)) -> Option<Arc<Frame>> {
        let mut out = Frame::new(size.0, size.1);
        draw_set(&mut out, id, c, |part| match part {
            SetPart::Input(i) => self.small_picture(i, c, depth + 1, size),
            SetPart::Decor(look, front) => self.pics.decor(&mut self.cpu, look, front, size.0, size.1),
        })?;
        Some(Arc::new(out))
    }

    fn render_small(&mut self, id: u64, c: &Ctx, depth: u8, size: (usize, usize)) -> Option<Arc<Frame>> {
        let input = c.plan.snap.inputs.get(&id)?;
        let (w, h) = size;
        let mut base = match input.kind {
            Kind::Scene => None,
            Kind::Mix { output, .. } => output.and_then(|o| self.small_picture(o, c, depth + 1, size)),
            Kind::VirtualSet { .. } => self.small_set_picture(id, c, depth, size),
            _ => c.rts.get(&id).and_then(|r| r.latest_picture()).map(|p| match p {
                InputPicture::Rgba(f) => Arc::new(f.thumbnail(w, h)),
                // Only the pixels the card looks at are converted.
                InputPicture::Nv12(n) => Arc::new(n.thumbnail(w, h)),
            }),
        };
        if let (true, Some(src)) = (input.needs_processing(), &base) {
            let fill = input
                .key
                .fill_input
                .filter(|_| input.key.mode == KeyMode::Fill)
                .and_then(|f| self.small_picture(f, c, depth + 1, size));
            base = Some(Arc::new(processed(src, input, fill.as_deref())));
        }
        if !draws_layers_on_top(input) {
            return base;
        }
        let mut out = base.map_or_else(|| Frame::new(w, h), |b| (*b).clone());
        for l in input.layers.iter().filter(|l| l.visible && l.input != id) {
            if let Some(p) = self.small_picture(l.input, c, depth + 1, size) {
                draw_layer(&mut out, &p, l, 255);
            }
        }
        if matches!(input.kind, Kind::Scene) && input.needs_processing() {
            return Some(Arc::new(processed(&out, input, None)));
        }
        Some(Arc::new(out))
    }
}

impl<P: Painter> Pictures<P> {
    /// The input's finished picture, reused until something in it changes.
    fn picture(&mut self, p: &mut P, id: u64, c: &Ctx, depth: u8) -> Option<Pic<P>> {
        if depth > MAX_DEPTH {
            return None;
        }
        let sig = sig(id, c, depth);
        if let Some(m) = self.memo.get(&id)
            && m.sig == sig
        {
            return m.pic.clone();
        }
        let pic = self.render(p, id, c, depth);
        self.memo.insert(id, Memo { sig, pic: pic.clone() });
        pic
    }

    fn base_picture(&mut self, p: &mut P, id: u64, c: &Ctx, depth: u8) -> Option<Pic<P>> {
        let input = c.plan.snap.inputs.get(&id)?;
        let mut base = match input.kind {
            Kind::Scene => None,
            Kind::Mix { output, .. } => self.mix_picture(p, id, output, c, depth),
            Kind::VirtualSet { .. } => self.set_picture(p, id, c, depth),
            _ => c.rts.get(&id).and_then(|r| r.latest_picture().map(|pic| (r, pic))).map(
                |(r, pic)| match pic {
                    InputPicture::Rgba(f) => p.source(f),
                    InputPicture::Nv12(n) => p.source_nv12(n.clone(), &|| r.rgba_of(&n)),
                },
            ),
        };
        if input.needs_processing()
            && let Some(src) = &base
        {
            let fill = input
                .key
                .fill_input
                .filter(|_| input.key.mode == KeyMode::Fill)
                .and_then(|f| self.picture(p, f, c, depth + 1));
            base = Some(p.process(src, input, fill.as_ref()));
        }
        base
    }

    fn mix_picture(&mut self, p: &mut P, id: u64, output: Option<u64>, c: &Ctx, depth: u8) -> Option<Pic<P>> {
        let to = output.and_then(|o| self.picture(p, o, c, depth + 1));
        let Some((from, t)) = c.plan.fades.get(&id).copied() else { return to };
        let from = from.and_then(|o| self.picture(p, o, c, depth + 1));
        let (w, h) = (c.plan.snap.w, c.plan.snap.h);
        let black = p.black(w, h);
        let usable =
            |f: Option<Pic<P>>| f.filter(|f| P::Canvas::pic_size(f) == (w, h)).unwrap_or(black.clone());
        let (a, b) = (usable(from), usable(to));
        let mut out = p.canvas(w, h);
        out.mix(&a, &b, t);
        Some(p.done(out))
    }

    /// A virtual set at full size, see `draw_set`.
    fn set_picture(&mut self, p: &mut P, id: u64, c: &Ctx, depth: u8) -> Option<Pic<P>> {
        let (w, h) = (c.plan.snap.w, c.plan.snap.h);
        let mut out = p.canvas(w, h);
        draw_set(&mut out, id, c, |part| match part {
            SetPart::Input(i) => self.picture(p, i, c, depth + 1),
            SetPart::Decor(look, front) => self.decor(p, look, front, w, h),
        })?;
        Some(p.done(out))
    }

    /// A built-in decor is drawn once per size, then reused.
    fn decor(&mut self, p: &mut P, look: SetLook, front: bool, w: usize, h: usize) -> Option<Pic<P>> {
        let key = (look, front, w, h);
        if let Some(pic) = self.looks.get(&key) {
            return Some(pic.clone());
        }
        let f = if front { sets::desk(look, w, h) } else { sets::backdrop(look, w, h) }?;
        // Sizes left behind by a change of format are not worth keeping.
        if self.looks.len() >= 8 {
            self.looks.clear();
        }
        let pic = p.source(Arc::new(f));
        self.looks.insert(key, pic.clone());
        Some(pic)
    }

    fn render(&mut self, p: &mut P, id: u64, c: &Ctx, depth: u8) -> Option<Pic<P>> {
        let input = c.plan.snap.inputs.get(&id)?;
        let base = self.base_picture(p, id, c, depth);
        if !draws_layers_on_top(input) {
            return base;
        }
        let scene = matches!(input.kind, Kind::Scene);
        let (w, h) = (c.plan.snap.w, c.plan.snap.h);
        let mut out = match &base {
            Some(b) if P::Canvas::pic_size(b) == (w, h) => p.canvas_from(b),
            _ => p.canvas(w, h),
        };
        for l in input.layers.iter().filter(|l| l.visible && l.input != id) {
            if let Some(pic) = self.picture(p, l.input, c, depth + 1) {
                draw_layer(&mut out, &pic, l, 255);
            }
        }
        let out = p.done(out);
        // A scene has no picture of its own: its settings act on the result.
        if scene && input.needs_processing() {
            return Some(p.process(&out, input, None));
        }
        Some(out)
    }

    /// Layers matching on both sides travel to their new place; the rest
    /// fade, as the Merge transition does.
    fn merge(&mut self, p: &mut P, out: &mut P::Canvas, from: Option<u64>, to: Option<u64>, t: f32, c: &Ctx) {
        let items = |id: Option<u64>| -> Vec<Layer> {
            let Some(input) = id.and_then(|i| c.plan.snap.inputs.get(&i)) else { return Vec::new() };
            let mut v = Vec::new();
            if !matches!(input.kind, Kind::Scene) {
                v.push(Layer::new(input.id, Placement::FULL));
            }
            if !matches!(input.kind, Kind::VirtualSet { .. }) {
                v.extend(input.layers.iter().filter(|l| l.visible));
            }
            v
        };
        let (a, b) = (items(from), items(to));
        out.clear();
        for l in a.iter().filter(|l| !b.iter().any(|o| o.input == l.input)) {
            if let Some(pic) = self.layer_source(p, l, from, c) {
                draw_layer(out, &pic, l, ((1.0 - t) * 255.0) as u8);
            }
        }
        for l in &b {
            match a.iter().find(|o| o.input == l.input) {
                Some(start) => {
                    let mut moved = *l;
                    moved.placement = start.placement.lerp(l.placement, t);
                    for k in 0..4 {
                        moved.crop[k] = start.crop[k] + (l.crop[k] - start.crop[k]) * t;
                    }
                    if let Some(pic) = self.layer_source(p, &moved, to, c) {
                        draw_layer(out, &pic, &moved, 255);
                    }
                }
                None => {
                    if let Some(pic) = self.layer_source(p, l, to, c) {
                        draw_layer(out, &pic, l, (t * 255.0) as u8);
                    }
                }
            }
        }
    }

    /// An input's own base when it stands for itself, else the layer's input.
    fn layer_source(&mut self, p: &mut P, l: &Layer, owner: Option<u64>, c: &Ctx) -> Option<Pic<P>> {
        if owner == Some(l.input) {
            self.base_picture(p, l.input, c, 1)
        } else {
            self.picture(p, l.input, c, 1)
        }
    }

    /// The output picture: the base or the transition under way, then the
    /// stinger, overlays and fade to black.
    fn compose(&mut self, p: &mut P, c: &Ctx, out: &mut P::Canvas) {
        let (w, h) = (c.plan.snap.w, c.plan.snap.h);
        let full = |f: &Pic<P>| P::Canvas::pic_size(f) == (w, h);
        match c.plan.base {
            Base::One(id) => match id.and_then(|i| self.picture(p, i, c, 0)) {
                Some(f) if full(&f) => out.copy_from(&f),
                _ => out.clear(),
            },
            Base::Mix { from, to, kind: TransKind::Merge, t } => self.merge(p, out, from, to, t, c),
            Base::Mix { from, to, kind, t } => {
                let black = p.black(w, h);
                let usable = |f: Option<Pic<P>>| f.filter(full).unwrap_or(black.clone());
                let a = usable(from.and_then(|i| self.picture(p, i, c, 0)));
                let b = usable(to.and_then(|i| self.picture(p, i, c, 0)));
                transitions::apply(out, &a, &b, kind, t);
            }
        }
        let stinger = c.plan.stinger.and_then(|(id, under)| Some((self.picture(p, id, c, 0)?, under)));
        if let Some((s, true)) = &stinger {
            out.blit_region(s, [0.0; 4], 0.0, 0.0, w as f32, h as f32, 255, 0.0);
        }
        for o in &c.plan.overlays {
            if let Some(pic) = self.picture(p, o.id, c, 0) {
                draw_overlay(out, &pic, o);
            }
        }
        if let Some((s, false)) = &stinger {
            out.blit_region(s, [0.0; 4], 0.0, 0.0, w as f32, h as f32, 255, 0.0);
        }
        out.finish(1.0 - c.plan.ftb);
    }
}

/// A virtual set's layers are its presenters, already drawn inside it under
/// its camera; everywhere else layers go on top of the input's picture.
fn draws_layers_on_top(input: &Input) -> bool {
    !matches!(input.kind, Kind::VirtualSet { .. }) && input.layers.iter().any(|l| l.visible)
}

/// What a virtual set is made of, from the back.
enum SetPart {
    Input(u64),
    /// A built-in decor: the backdrop, or the desk in front.
    Decor(SetLook, bool),
}

/// A virtual set through its camera: backdrop, presenters, then the desk in
/// front, each moved and enlarged by the camera. `part` gives each piece at
/// the size of `out`. `None` when `id` is no virtual set.
fn draw_set<C: Canvas>(
    out: &mut C,
    id: u64,
    c: &Ctx,
    mut part: impl FnMut(SetPart) -> Option<C::Pic>,
) -> Option<()> {
    let input = c.plan.snap.inputs.get(&id)?;
    let Kind::VirtualSet { look, background, foreground, .. } = input.kind else { return None };
    let view = c.plan.set_views.get(&id).copied().or_else(|| sets::resting_view(&input.kind))?;
    let mut draw = |out: &mut C, piece: SetPart, l: &Layer| {
        if let Some(pic) = part(piece) {
            let mut seen = *l;
            seen.placement = view.place(l.placement);
            draw_layer(out, &pic, &seen, 255);
        }
    };
    let whole = Layer::new(id, Placement::FULL);
    draw(out, background.map_or(SetPart::Decor(look, false), SetPart::Input), &whole);
    for l in input.layers.iter().filter(|l| l.visible && l.input != id) {
        draw(out, SetPart::Input(l.input), l);
    }
    draw(out, foreground.map_or(SetPart::Decor(look, true), SetPart::Input), &whole);
    Some(())
}

fn draw_layer<C: Canvas>(out: &mut C, pic: &C::Pic, l: &Layer, opacity: u8) {
    let p = l.placement;
    let (ow, oh) = out.size();
    if p.is_full() && l.crop == [0.0; 4] && l.border.thickness <= 0.0 && C::pic_size(pic) == (ow, oh) {
        out.blend_over(pic, opacity);
        return;
    }
    let (fw, fh) = (ow as f32, oh as f32);
    let (w, h) = (fw * p.scale, fh * p.scale);
    let x = fw * p.x + l.crop[0] * w;
    let y = fh * p.y + l.crop[2] * h;
    let cw = w * (1.0 - l.crop[0] - l.crop[1]);
    let ch = h * (1.0 - l.crop[2] - l.crop[3]);
    let (t, radius) = border_size(&l.border, p.scale, fw.max(fh));
    if t > 0.0 {
        let outer = if radius > 0.0 { radius + t } else { 0.0 };
        out.fill_round(x - t, y - t, cw + 2.0 * t, ch + 2.0 * t, outer, l.border.color, opacity);
    }
    out.blit_region(pic, l.crop, x, y, cw, ch, opacity, radius);
}

/// A border belongs to the picture it frames: its thickness and corners are
/// set at full size and shrink with it, and with the frame it is drawn on, so
/// a card shows the same proportions as the output.
fn border_size(b: &Border, scale: f32, longest_side: f32) -> (f32, f32) {
    let k = scale * longest_side / 1920.0;
    (b.thickness * k, b.radius * k)
}

/// Places an overlay at its stage of coming on, per its effect.
fn draw_overlay<C: Canvas>(out: &mut C, pic: &C::Pic, o: &OverlayDraw) {
    let (ow, oh) = out.size();
    let (fw, fh) = (ow as f32, oh as f32);
    let p = if o.cfg.pip { o.cfg.placement } else { Placement::FULL };
    let (mut x, mut y) = (fw * p.x, fh * p.y);
    let (mut w, mut h) = (fw * p.scale, fh * p.scale);
    let mut crop = [0.0; 4];
    let mut opacity = 255.0;
    let t = o.t;
    match o.cfg.effect {
        TransKind::Cut => {}
        TransKind::Zoom | TransKind::CrossZoom | TransKind::Fly | TransKind::FlyRotate => {
            x += w * (1.0 - t) / 2.0;
            y += h * (1.0 - t) / 2.0;
            w *= t;
            h *= t;
        }
        TransKind::Wipe | TransKind::WipeReverse => {
            crop[1] = 1.0 - t;
            w *= t;
        }
        TransKind::VerticalWipe | TransKind::VerticalWipeReverse | TransKind::RollerDoor => {
            crop[3] = 1.0 - t;
            h *= t;
        }
        TransKind::Slide | TransKind::SlideReverse => x -= (x + w) * (1.0 - t),
        TransKind::VerticalSlide | TransKind::VerticalSlideReverse => y += (fh - y) * (1.0 - t),
        _ => opacity *= t,
    }
    let (th, round) = border_size(&o.cfg.border, p.scale, fw.max(fh));
    if o.cfg.pip && th > 0.0 {
        let outer = if round > 0.0 { round + th } else { 0.0 };
        out.fill_round(x - th, y - th, w + 2.0 * th, h + 2.0 * th, outer, o.cfg.border.color, opacity as u8);
    }
    let radius = if o.cfg.pip { round } else { 0.0 };
    if t >= 1.0 && !o.cfg.pip && C::pic_size(pic) == (ow, oh) {
        out.blend_over(pic, 255);
    } else {
        out.blit_region(pic, crop, x, y, w, h, opacity as u8, radius);
    }
}

impl Engine {
    pub(crate) fn video_loop(self: Arc<Self>) {
        let mut m = Mixer::default();
        let mut last = Instant::now();
        let mut pace = Pace::new(clock::now(), self.state.lock().unwrap().project.fps);
        let mut tick_n: u32 = 0;
        let mut window = Instant::now();
        let (mut ticks, mut composed) = (0u32, 0u32);
        let mut behind_for = 0u32;
        while !self.quit.load(Ordering::Relaxed) {
            let now = Instant::now();
            let dt = now.duration_since(last).as_secs_f32();
            last = now;
            let (watched, everything) = self.watched_by_outputs();
            let (plan, notes) = {
                let mut s = self.state.lock().unwrap();
                s.advance(now, dt);
                let notes = std::mem::take(&mut s.notes);
                (s.plan(now, watched), notes)
            };
            let fps = plan.snap.fps;
            pace.set_rate(fps);
            let rts: HashMap<u64, Arc<InputRt>> = self.rts.lock().unwrap().clone();
            let moving: HashMap<u64, bool> = {
                let s = self.state.lock().unwrap();
                s.project
                    .inputs
                    .iter()
                    .filter(|i| i.kind.is_live_feed() || i.kind.is_file_video())
                    .map(|i| (i.id, i.kind.is_live_feed()))
                    .collect()
            };
            for (id, rt) in &rts {
                rt.showing.store(everything || plan.showing.contains(id), Ordering::Relaxed);
                // A file is expected to send pictures only while it plays,
                // and once it has opened: reading it from disk may take a while.
                let watched = moving.get(id).is_some_and(|&live| live || (rt.is_playing() && rt.seq() > 0));
                rt.watch_signal(watched);
            }
            self.carry_out(&notes, &rts);
            self.watch_timelines(&mut m, &plan.snap, &rts);
            self.playlist_tick(now);

            let wanted = self.use_gpu.load(Ordering::Relaxed);
            if let Some(now_using) = m.choose_painter(wanted, gpu::Painter::open_soon) {
                *self.compositor.lock().unwrap() = now_using;
            }
            // Decoders started from now on pipe what this compositor works on.
            crate::sources::composing_on_card(wanted && !m.gpu_refused, rts.values().cloned());
            let c = Ctx { plan: &plan, rts: &rts };
            let t0 = Instant::now();
            // Before composing, so a delay shown on air is of this very tick.
            m.follow_project(self.project_generation.load(Ordering::Acquire));
            m.run_delays(&c, pace.stamp());
            let started = self.compose(&mut m, &c);
            let compose_us = t0.elapsed().as_micros() as u64;
            self.update_preview(&mut m, &c);
            if started {
                let t1 = Instant::now();
                self.collect_program(&mut m, &c);
                composed += 1;
                let mix_us = compose_us + t1.elapsed().as_micros() as u64;
                self.stats.mix_us.store(mix_us, Ordering::Relaxed);
                self.ping();
            }
            self.show_program_to_guests(&rts);
            let refresh_all = tick_n.is_multiple_of((fps / 6).max(1));
            self.update_routes(&mut m, &c, refresh_all);
            self.feed_outputs(&mut m, &c, pace.stamp());
            self.finish_ended();
            self.check_reconnects();
            self.update_thumbs(&mut m, &c, (fps / 6).max(1) as usize, THUMB_BUDGET);
            tick_n = tick_n.wrapping_add(1);
            ticks += 1;
            if window.elapsed() >= Duration::from_secs(1) {
                self.stats.ticks_per_sec.store(ticks, Ordering::Relaxed);
                self.stats.composed_per_sec.store(composed, Ordering::Relaxed);
                // A moment of strain is normal, when something starts or a
                // file opens; lasting several seconds is worth saying.
                behind_for = if ticks + ticks / 10 < fps { behind_for + 1 } else { 0 };
                self.stats.struggling.store(behind_for >= 4, Ordering::Relaxed);
                (ticks, composed) = (0, 0);
                window = Instant::now();
                self.check_outputs();
                m.forget_closed(&plan.snap);
            }

            self.stats.tick_times.record(now.elapsed());
            // A late tick gives up the ticks it overran: encoders repeat the
            // picture they have for those, as their sound goes on meanwhile.
            let step = pace.advance(clock::now(), 0);
            if step.wait.is_zero() {
                self.stats.late_ticks.fetch_add(1, Ordering::Relaxed);
            } else {
                thread::sleep(step.wait);
            }
        }
    }

    /// Inputs going somewhere other than the air, and whether a multiview
    /// shows every input at once.
    fn watched_by_outputs(&self) -> (Vec<u64>, bool) {
        let mut ids = Vec::new();
        let mut everything = false;
        let mut route = |r: &Route| match r {
            Route::Input(id) => ids.push(*id),
            Route::MultiView | Route::MultiView2 => everything = true,
            _ => {}
        };
        self.routes.lock().unwrap().iter().flatten().for_each(&mut route);
        self.srt.lock().unwrap().iter().for_each(|(r, _)| route(r));
        ids.extend(self.multi.lock().unwrap().iter().map(|(id, _)| *id));
        ids.extend(self.replay.lock().unwrap().cams.iter().map(|c| c.input));
        ids.extend(self.ending.lock().unwrap().list.iter().filter_map(|e| e.input));
        (ids, everything)
    }

    fn carry_out(self: &Arc<Self>, notes: &[Note], rts: &HashMap<u64, Arc<InputRt>>) {
        for note in notes {
            match *note {
                Note::Trigger(id, event) => self.fire(id, event),
                Note::Play(id) => {
                    if let Some(rt) = rts.get(&id) {
                        rt.playing.store(true, Ordering::Relaxed);
                    }
                }
                Note::Pause(id) => {
                    if let Some(rt) = rts.get(&id) {
                        rt.playing.store(false, Ordering::Relaxed);
                    }
                }
                Note::Restart(id) => {
                    if let Some(rt) = rts.get(&id) {
                        rt.seek_ms.store(0, Ordering::Relaxed);
                    }
                }
                Note::FirstItem(id) => {
                    if let Some(rt) = rts.get(&id) {
                        rt.select.store(0, Ordering::Relaxed);
                    }
                }
            }
        }
    }

    /// Runs an input's triggers for an event, each after its own delay.
    pub(crate) fn fire(self: &Arc<Self>, id: u64, event: TriggerEvent) {
        let list: Vec<Trigger> = {
            let s = self.state.lock().unwrap();
            let Some(input) = s.input(id) else { return };
            input.triggers.iter().filter(|t| t.event == event).cloned().collect()
        };
        if list.is_empty() {
            return;
        }
        let engine = self.clone();
        // In list order, one after another, as tasks of the same event run.
        thread::spawn(move || {
            for t in list {
                thread::sleep(Duration::from_millis(t.delay_ms.min(30_000) as u64));
                let input = if t.input.is_empty() { id.to_string() } else { t.input.clone() };
                let args = crate::functions::Args::new().input(&input).value(&t.value);
                let _ = engine.call(&t.function, &args);
            }
        });
    }

    /// Fires the triggers that depend on playing position.
    fn watch_timelines(self: &Arc<Self>, m: &mut Mixer, snap: &Snapshot, rts: &HashMap<u64, Arc<InputRt>>) {
        for input in snap.inputs.values().filter(|i| !i.triggers.is_empty()) {
            let Some(rt) = rts.get(&input.id) else { continue };
            let done = rt.completions.load(Ordering::Relaxed);
            let seen = m.completions.insert(input.id, done).unwrap_or(done);
            if done > seen {
                self.fire(input.id, TriggerEvent::OnCompletion);
                self.fire(input.id, TriggerEvent::OnCountdownCompleted);
            }
            let pos = rt.pos_ms.load(Ordering::Relaxed);
            let dur = pos + rt.remaining_ms();
            let was = m.positions.insert(input.id, pos).unwrap_or(pos);
            for t in &input.triggers {
                let crossed = match t.event {
                    TriggerEvent::OnPlaybackTime | TriggerEvent::OnCountdownTime => {
                        was < t.time_ms && pos >= t.time_ms
                    }
                    TriggerEvent::OnPlaybackRemaining | TriggerEvent::OnCountdownRemaining => {
                        let edge = dur.saturating_sub(t.time_ms);
                        dur > 0 && was < edge && pos >= edge
                    }
                    _ => false,
                };
                if crossed {
                    self.fire(input.id, t.event);
                }
            }
        }
    }

    fn playlist_tick(self: &Arc<Self>, now: Instant) {
        let due = {
            let s = self.state.lock().unwrap();
            let manual = s.project.playlist.manual;
            s.playlist_on && !manual && s.playlist_next.is_none_or(|n| now >= n)
        };
        if due {
            self.playlist_step();
        }
    }

    /// Moves to the next playlist item.
    pub fn playlist_step(&self) {
        let mut s = self.state.lock().unwrap();
        let list = s.project.playlist.clone();
        if list.items.is_empty() {
            s.playlist_on = false;
            return;
        }
        if s.playlist_index >= list.items.len() {
            if !list.looped {
                s.playlist_on = false;
                s.playlist_index = 0;
                return;
            }
            s.playlist_index = 0;
        }
        if s.playlist_index == 0 && list.clear_overlays {
            s.all_overlays_off();
        }
        let item = list.items[s.playlist_index].clone();
        s.playlist_index += 1;
        if item.overlay {
            s.set_overlay(0, Some(item.input));
        } else {
            s.set_preview(item.input);
            s.run_transition(item.trans, item.trans_ms);
        }
        let rt = self.rt(item.input);
        if let (Some(rt), Some(at)) = (&rt, item.start_ms) {
            rt.seek_ms.store(at as i64, Ordering::Relaxed);
        }
        let own = rt.map_or(0, |r| r.remaining_ms());
        let wait = if item.duration_ms > 0 { item.duration_ms } else { own.max(1000) };
        s.playlist_next = Some(Instant::now() + Duration::from_millis(wait));
    }

    /// Returns true when a new picture is on its way. On the processor it is
    /// published at once; from the graphics card, by `collect_program`.
    fn compose(&self, m: &mut Mixer, c: &Ctx) -> bool {
        let (w, h) = (c.plan.snap.w, c.plan.snap.h);
        let mut sig = DefaultHasher::new();
        c.plan.snap.version.hash(&mut sig);
        (w, h, c.plan.ftb.to_bits()).hash(&mut sig);
        match c.plan.base {
            Base::One(id) => opt_sig(id, c).hash(&mut sig),
            Base::Mix { from, to, t, .. } => {
                (opt_sig(from, c), opt_sig(to, c), t.to_bits()).hash(&mut sig);
            }
        }
        if let Some((id, _)) = c.plan.stinger {
            self::sig(id, c, 0).hash(&mut sig);
        }
        for o in &c.plan.overlays {
            (self::sig(o.id, c, 0), o.t.to_bits()).hash(&mut sig);
        }
        let sig = sig.finish();
        if sig == m.last_sig {
            return false;
        }
        m.last_sig = sig;

        if let Some(out) = m.compose_program(c, &self.nv12_sizes()) {
            self.publish_program(m, out, Vec::new());
        }
        true
    }

    /// Waits for the output picture coming back from the graphics card.
    fn collect_program(&self, m: &mut Mixer, c: &Ctx) {
        if let Some((out, nv)) = m.collect_program(c) {
            self.publish_program(m, out, nv);
        }
    }

    /// The sizes the recordings and streams, and those still ending, take the
    /// program as NV12 at, each once however many outputs are of it.
    pub(crate) fn nv12_sizes(&self) -> Vec<(usize, usize)> {
        let mut sizes = Vec::new();
        let recorders = self.recorders.lock().unwrap();
        let streamers = self.streamers.lock().unwrap();
        let ending = self.ending.lock().unwrap();
        let ending = ending.list.iter().map(|e| &e.encoder);
        for enc in recorders.iter().chain(streamers.iter()).chain(ending).filter(|e| e.takes_nv12()) {
            if !sizes.contains(&enc.size()) {
                sizes.push(enc.size());
            }
        }
        sizes
    }

    fn publish_program(&self, m: &mut Mixer, out: Frame, nv: Vec<Nv12>) {
        let out = Arc::new(out);
        for nv in nv {
            m.keep_nv12(out.clone(), Arc::new(nv));
        }
        let old = std::mem::replace(&mut *self.program.lock().unwrap(), out);
        m.pool.push(old);
        self.program_seq.fetch_add(1, Ordering::Release);
    }

    fn update_preview(&self, m: &mut Mixer, c: &Ctx) {
        let sig = opt_sig(c.plan.preview, c);
        if sig == m.preview_sig {
            return;
        }
        m.preview_sig = sig;
        *self.preview.lock().unwrap() = c.plan.preview.and_then(|i| m.picture(i, c, 0));
        self.preview_seq.fetch_add(1, Ordering::Release);
        self.ping();
    }

    fn route_frame(&self, route: Route, m: &mut Mixer, c: &Ctx) -> Option<Arc<Frame>> {
        match route {
            Route::Output => Some(self.program.lock().unwrap().clone()),
            Route::Preview => self.preview.lock().unwrap().clone(),
            Route::Input(id) => m.picture(id, c, 0),
            Route::MultiView => Some(Arc::new(multiview(m, c, false))),
            Route::MultiView2 => Some(Arc::new(multiview(m, c, true))),
        }
    }

    fn update_routes(&self, m: &mut Mixer, c: &Ctx, refresh_multiview: bool) {
        let routes = *self.routes.lock().unwrap();
        let mut changed = false;
        for (n, route) in routes.iter().enumerate() {
            let Some(route) = *route else { continue };
            let multi = matches!(route, Route::MultiView | Route::MultiView2);
            if multi && !refresh_multiview {
                continue;
            }
            let frame = self.route_frame(route, m, c);
            let sig = frame.as_ref().map_or(0, |f| Arc::as_ptr(f) as u64);
            if sig != m.route_sig[n] {
                m.route_sig[n] = sig;
                self.route_frames.lock().unwrap()[n] = frame;
                changed = true;
            }
        }
        if changed {
            self.route_seq.fetch_add(1, Ordering::Release);
            self.ping();
        }
    }

    /// `at` is the time on the shared clock this tick stands for: encoders
    /// place the picture by it, and replays find pictures by it.
    fn feed_outputs(&self, m: &mut Mixer, c: &Ctx, at: u64) {
        let out = self.program.lock().unwrap().clone();
        m.forget_old_programs(&out);
        // Each output takes the program at its own size and rate: those of one
        // size share the picture, which was made once for them.
        let push = |m: &mut Mixer, enc: &Encoder| {
            if !enc.due() {
                return;
            }
            match enc.takes_nv12().then(|| m.nv12_at(&out, enc.size())).flatten() {
                Some(n) => enc.push_nv12(n, at),
                None => enc.push_video(m.frame_at(&out, enc.size()), at),
            }
        };
        self.recorders.lock().unwrap().iter().for_each(|e| push(m, e));
        self.streamers.lock().unwrap().iter().for_each(|e| push(m, e));
        for net in self.net.lock().unwrap().iter() {
            net.push_video(out.clone());
        }
        for (id, enc) in self.multi.lock().unwrap().iter() {
            if enc.due()
                && let Some(f) = m.picture(*id, c, 0)
            {
                enc.push_video(m.fit(f, enc.size()), at);
            }
        }
        let srt: Vec<Route> = self.srt.lock().unwrap().iter().map(|(r, _)| *r).collect();
        for (n, route) in srt.into_iter().enumerate() {
            if let Some(f) = self.route_frame(route, m, c)
                && let Some((_, enc)) = self.srt.lock().unwrap().get(n)
                && enc.due()
            {
                enc.push_video(m.fit(f, enc.size()), at);
            }
        }
        let cams: Vec<u64> = self.replay.lock().unwrap().cams.iter().map(|c| c.input).collect();
        for (n, id) in cams.into_iter().enumerate() {
            if let Some(f) = m.picture(id, c, 0)
                && let Some(cam) = self.replay.lock().unwrap().cams.get(n)
            {
                cam.encoder.push_video(f, at);
            }
        }
        // Last, after the lists a stopped recording leaves: see `Endings`.
        let inputs: Vec<u64> = self.ending.lock().unwrap().list.iter().filter_map(|e| e.input).collect();
        let pictures: Vec<(u64, Arc<Frame>)> =
            inputs.into_iter().filter_map(|id| m.picture(id, c, 0).map(|f| (id, f))).collect();
        for e in self.ending.lock().unwrap().list.iter() {
            let picture = match e.input {
                None => {
                    push(m, &e.encoder);
                    continue;
                }
                Some(id) => pictures.iter().find(|(i, _)| *i == id).map(|(_, f)| f),
            };
            if let Some(f) = picture
                && e.encoder.due()
            {
                e.encoder.push_video(m.fit(f.clone(), e.encoder.size()), at);
            }
        }
        m.forget_unused_fits();
    }

    /// Brings the input cards up to date, a few at a time. Each is a pass
    /// over a picture of the input, a few milliseconds at 1080p, so doing all
    /// of them on one tick made that tick late once enough inputs played: a
    /// round goes on over the ticks after it starts, each spending at most
    /// `budget` (one card at least). A round starts at least `interval` ticks
    /// after the last one started (`fps / 6`, so six a second) and only when
    /// the last one has ended: with `n` inputs and one card per tick a card
    /// is redone every `max(interval, n)` ticks, not every `interval`.
    fn update_thumbs(&self, m: &mut Mixer, c: &Ctx, interval: usize, budget: Duration) {
        let order = &c.plan.snap.order;
        m.thumb_wait = m.thumb_wait.saturating_sub(1);
        if m.thumb_left == 0 && m.thumb_wait == 0 {
            m.thumb_left = order.len();
            m.thumb_wait = interval;
        }
        let start = Instant::now();
        let mut any = false;
        let mut first = true;
        while m.thumb_left > 0 && !order.is_empty() && (first || start.elapsed() < budget) {
            m.thumb_left -= 1;
            // Where the last round stopped, so every card gets its turn.
            let id = order[m.thumb_next % order.len()];
            m.thumb_next = (m.thumb_next + 1) % order.len();
            let sig = sig(id, c, 0);
            if m.thumb_sig.get(&id) == Some(&sig) {
                continue;
            }
            first = false;
            // Keeps the output's shape, wide or vertical.
            let (w, h) = (c.plan.snap.w, c.plan.snap.h);
            let th = (THUMB_W * h / w.max(1)).clamp(1, THUMB_H);
            let size = ((th * w / h.max(1)).max(1), th);
            if let Some(small) = m.small_picture(id, c, 0, size) {
                let stamp = self.thumb_clock.fetch_add(1, Ordering::Relaxed) + 1;
                self.thumbs.lock().unwrap().insert(id, (stamp, small));
                m.thumb_sig.insert(id, sig);
                any = true;
            }
        }
        if any {
            self.ping();
        }
    }
}

/// Preview and output above, inputs below, each with its title.
fn multiview(m: &mut Mixer, c: &Ctx, inputs_only: bool) -> Frame {
    let (w, h) = (c.plan.snap.w, c.plan.snap.h);
    let mut out = Frame::solid(w, h, [8, 8, 10]);
    let (fw, fh) = (w as f32, h as f32);
    let orange = [242, 140, 0];
    let green = [10, 160, 30];
    let mut cell =
        |m: &mut Mixer, id: Option<u64>, x: f32, y: f32, cw: f32, ch: f32, tally: Option<[u8; 3]>| {
            let Some(id) = id else { return };
            if let Some(p) = m.picture(id, c, 0) {
                out.blit_region(&p, [0.0; 4], x + 2.0, y + 2.0, cw - 4.0, ch - 4.0, 255, 0.0);
            }
            if let Some(col) = tally {
                for (bx, by, bw, bh) in
                    [(x, y, cw, 3.0), (x, y + ch - 3.0, cw, 3.0), (x, y, 3.0, ch), (x + cw - 3.0, y, 3.0, ch)]
                {
                    out.fill_round(bx, by, bw, bh, 0.0, col, 255);
                }
            }
            let name = c.plan.snap.inputs.get(&id).map_or("", |i| i.name.as_str());
            let px = fh * 0.024;
            out.fill_round(x + 2.0, y + ch - px * 1.5, cw - 4.0, px * 1.4, 0.0, [0, 0, 0], 170);
            text::draw(&mut out, name, x + 8.0, y + ch - px * 1.45, px, [255, 255, 255], false);
        };
    let program = match c.plan.base {
        Base::One(id) => id,
        Base::Mix { to, .. } => to,
    };
    let order = &c.plan.snap.order;
    if inputs_only {
        for (n, id) in order.iter().take(16).enumerate() {
            let (x, y) = ((n % 4) as f32 * fw / 4.0, (n / 4) as f32 * fh / 4.0);
            let tally = if Some(*id) == program {
                Some(green)
            } else if Some(*id) == c.plan.preview {
                Some(orange)
            } else {
                None
            };
            cell(m, Some(*id), x, y, fw / 4.0, fh / 4.0, tally);
        }
    } else {
        cell(m, c.plan.preview, 0.0, 0.0, fw / 2.0, fh / 2.0, Some(orange));
        cell(m, program, fw / 2.0, 0.0, fw / 2.0, fh / 2.0, Some(green));
        for (n, id) in order.iter().take(8).enumerate() {
            let (x, y) = ((n % 4) as f32 * fw / 4.0, fh / 2.0 + (n / 4) as f32 * fh / 4.0);
            cell(m, Some(*id), x, y, fw / 4.0, fh / 4.0, None);
        }
    }
    out.make_opaque();
    out
}

#[cfg(test)]
#[path = "mixer_gpu_tests.rs"]
mod gpu_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx_fixture() -> (Plan, HashMap<u64, Arc<InputRt>>) {
        let mut p = Project::blank();
        p.out_w = 64;
        p.out_h = 36;
        p.inputs = vec![
            Input::new(1, "A", Kind::Scene),
            Input::new(2, "B", Kind::Scene)
                .with_layers(vec![Layer::new(1, Placement { x: 0.5, y: 0.5, scale: 0.5 })]),
        ];
        p.program = Some(2);
        let mut s = State::new(p);
        (s.plan(Instant::now(), Vec::new()), HashMap::new())
    }

    /// A thickness of 20 on a picture at 30 % is about 6 pixels at 1080p, with
    /// square corners, as saved projects expect.
    #[test]
    fn a_border_shrinks_with_its_picture_and_keeps_square_corners() {
        let mut out = Frame::solid(1920, 1080, [0, 0, 0]);
        let pic = Arc::new(Frame::solid(1920, 1080, [0, 0, 255]));
        let mut l = Layer::new(1, Placement { x: 0.5, y: 0.5, scale: 0.3 });
        l.border.thickness = 20.0;
        draw_layer(&mut out, &pic, &l, 255);
        let red = |x: usize, y: usize| out.data[(y * 1920 + x) * 4];
        let (x0, y0) = (960, 540);
        let width = (1..30).take_while(|n| red(x0 - n, y0 + 100) > 200).count();
        assert!((5..=7).contains(&width), "{width} pixels");
        assert!(red(x0 - 5, y0 - 5) > 200, "the outer corner is square");
    }

    #[test]
    fn a_border_keeps_its_proportions_on_a_card() {
        let border = Border { thickness: 20.0, ..Border::default() };
        let full = border_size(&border, 0.3, 1920.0).0;
        let card = border_size(&border, 0.3, 214.0).0;
        assert!((full / card - 1920.0 / 214.0).abs() < 0.01);
    }

    /// Off air costs little only if the sources are told: an input inside a
    /// scene on air counts, one nobody sees does not.
    #[test]
    fn only_what_can_be_seen_counts_as_showing() {
        let mut p = Project::blank();
        p.inputs = vec![
            Input::new(1, "Dedans", Kind::Bars),
            Input::new(2, "Scène", Kind::Scene).with_layers(vec![Layer::new(1, Placement::FULL)]),
            Input::new(3, "Aperçu", Kind::Bars),
            Input::new(4, "Rien", Kind::Bars),
            Input::new(5, "Vers une sortie", Kind::Bars),
        ];
        p.program = Some(2);
        p.preview = Some(3);
        let plan = State::new(p).plan(Instant::now(), vec![5]);
        assert_eq!(plan.showing, HashSet::from([1, 2, 3, 5]));
    }

    #[test]
    fn a_card_is_made_at_card_size_with_its_layers() {
        let mut p = Project::blank();
        p.out_w = 640;
        p.out_h = 360;
        p.inputs = vec![
            Input::new(1, "Source", Kind::Bars),
            Input::new(2, "Scène", Kind::Scene)
                .with_layers(vec![Layer::new(1, Placement { x: 0.5, y: 0.0, scale: 0.5 })]),
        ];
        let plan = State::new(p).plan(Instant::now(), Vec::new());
        let rt = InputRt::new(false, true);
        rt.publish(Frame::solid(640, 360, [255, 0, 0]));
        let rts = HashMap::from([(1, rt)]);
        let c = Ctx { plan: &plan, rts: &rts };
        let mut m = Mixer::default();
        let f = m.small_picture(2, &c, 0, (64, 36)).unwrap();
        assert_eq!((f.w, f.h), (64, 36));
        assert_eq!(f.data[(5 * 64 + 48) * 4], 255, "inside the layer");
        assert_eq!(f.data[(30 * 64 + 10) * 4 + 3], 0, "outside it");
        assert!(m.pics.memo.is_empty(), "nothing composed at full size");
    }

    #[test]
    fn a_scene_is_transparent_where_it_has_no_layer() {
        let (plan, rts) = ctx_fixture();
        let c = Ctx { plan: &plan, rts: &rts };
        let mut m = Mixer::default();
        let f = m.picture(2, &c, 0).unwrap();
        assert_eq!(f.data[3], 0);
    }

    #[test]
    fn a_picture_is_reused_until_it_changes() {
        let (plan, rts) = ctx_fixture();
        let c = Ctx { plan: &plan, rts: &rts };
        let mut m = Mixer::default();
        let a = m.picture(2, &c, 0).unwrap();
        let b = m.picture(2, &c, 0).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
    }

    #[test]
    fn layer_loops_stop_instead_of_hanging() {
        let mut p = Project::blank();
        p.out_w = 32;
        p.out_h = 18;
        p.inputs = vec![
            Input::new(1, "A", Kind::Scene).with_layers(vec![Layer::new(2, Placement::FULL)]),
            Input::new(2, "B", Kind::Scene).with_layers(vec![Layer::new(1, Placement::FULL)]),
        ];
        let mut s = State::new(p);
        let plan = s.plan(Instant::now(), Vec::new());
        let rts = HashMap::new();
        let c = Ctx { plan: &plan, rts: &rts };
        assert!(Mixer::default().picture(1, &c, 0).is_some());
    }

    /// A tick's time on the shared clock, as the video loop's pace gives it.
    fn tick(n: u64) -> u64 {
        10 * clock::NS + n * clock::NS / 30
    }

    /// A delay of a scene shows the scene as composed, the set number of
    /// ticks later; a delay of that delay, listed first, still adds its own
    /// time to the same tick's picture of the first.
    #[test]
    fn a_delay_shows_its_source_as_composed_ticks_later() {
        let mut p = Project::blank();
        (p.out_w, p.out_h, p.fps) = (32, 18, 30);
        p.inputs = vec![
            Input::new(4, "Retard du retard", Kind::VideoDelay { source: Some(3), ms: 200 }),
            Input::new(1, "Caméra", Kind::Bars),
            Input::new(2, "Scène", Kind::Scene).with_layers(vec![Layer::new(1, Placement::FULL)]),
            Input::new(3, "Retard", Kind::VideoDelay { source: Some(2), ms: 100 }),
        ];
        let plan = State::new(p).plan(Instant::now(), Vec::new());
        assert!(plan.showing.contains(&1), "a delay watches its source, on air or not");
        let camera = InputRt::new(false, true);
        let rts = HashMap::from([
            (1, camera.clone()),
            (3, InputRt::new(false, true)),
            (4, InputRt::new(false, true)),
        ]);
        let c = Ctx { plan: &plan, rts: &rts };
        let mut m = Mixer::default();
        let red = |id: u64| rts[&id].latest().map(|f| f.data[0] as u64);
        for n in 0..30u64 {
            camera.publish(Frame::solid(32, 18, [n as u8 * 8, 0, 0]));
            m.run_delays(&c, tick(n));
            assert_eq!(red(3), Some(n.saturating_sub(3) * 8), "tick {n}");
            assert_eq!(red(4), Some(n.saturating_sub(9) * 8), "tick {n}");
        }
        let held = rts[&3].seq();
        for n in 30..33 {
            m.run_delays(&c, tick(n));
        }
        let seq = rts[&3].seq();
        assert!(seq > held, "what it held plays out");
        m.run_delays(&c, tick(33));
        assert_eq!(rts[&3].seq(), seq, "a still source changes nothing once it has played out");

        // Another project whose delay has the same number starts afresh.
        m.follow_project(1);
        camera.publish(Frame::solid(32, 18, [200, 0, 0]));
        m.run_delays(&c, tick(34));
        assert_eq!(red(3), Some(200), "nothing kept from the last project");
    }

    /// Its source closed, a delay still plays what it kept, then shows nothing.
    #[test]
    fn a_delay_plays_out_what_it_kept_of_a_closed_source() {
        let mut p = Project::blank();
        (p.out_w, p.out_h, p.fps) = (32, 18, 30);
        p.inputs = vec![
            Input::new(1, "Caméra", Kind::Bars),
            Input::new(2, "Retard", Kind::VideoDelay { source: Some(1), ms: 100 }),
        ];
        let mut s = State::new(p);
        let camera = InputRt::new(false, true);
        let rts = HashMap::from([(1, camera.clone()), (2, InputRt::new(false, true))]);
        let mut m = Mixer::default();
        for n in 0..10u64 {
            camera.publish(Frame::solid(32, 18, [n as u8 * 8, 0, 0]));
            let plan = s.plan(Instant::now(), Vec::new());
            m.run_delays(&Ctx { plan: &plan, rts: &rts }, tick(n));
        }
        s.close_input(1);
        let plan = s.plan(Instant::now(), Vec::new());
        let shown: Vec<Option<u8>> = (10..15u64)
            .map(|n| {
                m.run_delays(&Ctx { plan: &plan, rts: &rts }, tick(n));
                rts[&2].latest().map(|f| f.data[0])
            })
            .collect();
        assert_eq!(shown, [Some(56), Some(64), Some(72), None, None]);
    }

    #[test]
    fn layer_crop_keeps_its_place() {
        let mut out = Frame::solid(100, 100, [0, 0, 0]);
        let pic = Arc::new(Frame::solid(100, 100, [255, 0, 0]));
        let mut l = Layer::new(1, Placement { x: 0.0, y: 0.0, scale: 1.0 });
        l.crop = [0.5, 0.0, 0.0, 0.0];
        draw_layer(&mut out, &pic, &l, 255);
        assert_eq!(out.data[(50 * 100 + 10) * 4], 0);
        assert_eq!(out.data[(50 * 100 + 80) * 4], 255);
    }

    #[test]
    fn overlay_picture_in_picture_stays_in_its_box() {
        let mut out = Frame::solid(100, 100, [0, 0, 0]);
        let pic = Arc::new(Frame::solid(100, 100, [0, 255, 0]));
        let cfg = OverlayCfg {
            pip: true,
            placement: Placement { x: 0.5, y: 0.5, scale: 0.25 },
            ..OverlayCfg::default()
        };
        draw_overlay(&mut out, &pic, &OverlayDraw { id: 1, t: 1.0, cfg });
        assert_eq!(out.data[(60 * 100 + 60) * 4 + 1], 255);
        assert_eq!(out.data[(10 * 100 + 10) * 4 + 1], 0);
    }

    /// Someone in front of a green screen, standing in the middle.
    fn presenter(w: usize, h: usize) -> Frame {
        let mut f = Frame::solid(w, h, [0, 255, 0]);
        f.fill_round(0.4 * w as f32, 0.2 * h as f32, 0.2 * w as f32, 0.8 * h as f32, 0.0, [200, 30, 30], 255);
        f
    }

    fn set_desk(camera: usize) -> (State, HashMap<u64, Arc<InputRt>>) {
        let mut p = Project::blank();
        p.out_w = 320;
        p.out_h = 180;
        let mut person = Input::new(1, "Présentatrice", Kind::Bars);
        person.key.mode = KeyMode::Chroma;
        let mut kind = sets::new_set(SetLook::Studio);
        if let Kind::VirtualSet { camera: c, .. } = &mut kind {
            *c = camera;
        }
        let set = Input::new(2, "Plateau", kind).with_layers(vec![Layer::new(1, sets::presenter_spot(0))]);
        p.inputs = vec![person, set];
        let rt = InputRt::new(false, true);
        rt.publish(presenter(320, 180));
        (State::new(p), HashMap::from([(1, rt)]))
    }

    fn px(f: &Frame, x: f32, y: f32) -> [u8; 4] {
        let i = (((y * f.h as f32) as usize) * f.w + (x * f.w as f32) as usize) * 4;
        [f.data[i], f.data[i + 1], f.data[i + 2], f.data[i + 3]]
    }

    fn red(p: [u8; 4]) -> bool {
        p[0] > 150 && p[1] < 80 && p[2] < 80
    }

    /// Width of the presenter across the middle row, in pixels.
    fn body_width(f: &Frame) -> usize {
        (0..f.w).filter(|&x| red(px(f, (x as f32 + 0.5) / f.w as f32, 0.5))).count()
    }

    fn set_picture_at(s: &mut State, rts: &HashMap<u64, Arc<InputRt>>, now: Instant) -> Arc<Frame> {
        let plan = s.plan(now, Vec::new());
        let c = Ctx { plan: &plan, rts };
        Mixer::default().picture(2, &c, 0).unwrap()
    }

    #[test]
    fn a_keyed_presenter_stands_between_the_decor_and_the_desk() {
        let (mut s, rts) = set_desk(0);
        let f = set_picture_at(&mut s, &rts, Instant::now());
        let back = sets::backdrop(SetLook::Studio, 320, 180).unwrap();
        assert!(red(px(&f, 0.5, 0.5)), "the presenter shows: {:?}", px(&f, 0.5, 0.5));
        assert_eq!(px(&f, 0.3, 0.5), px(&back, 0.3, 0.5), "the green around the presenter is gone");
        assert_eq!(&px(&f, 0.5, 0.72)[..3], &[226, 230, 238], "the desk hides the presenter's legs");
        assert!(f.data.chunks(4).all(|p| p[3] == 255), "a set is opaque");
        let width = body_width(&f);
        assert!((36..=40).contains(&width), "at full width the body is 12 % of the set: {width}");

        let plan = s.plan(Instant::now(), Vec::new());
        let c = Ctx { plan: &plan, rts: &rts };
        let card = Mixer::default().small_picture(2, &c, 0, (64, 36)).unwrap();
        assert!(red(px(&card, 0.5, 0.5)) && !red(px(&card, 0.3, 0.5)), "the card shows the same set");
    }

    #[test]
    fn a_close_preset_enlarges_the_set_around_its_centre() {
        let (mut wide, rts) = set_desk(0);
        let (mut close, _) = set_desk(2);
        let a = set_picture_at(&mut wide, &rts, Instant::now());
        let b = set_picture_at(&mut close, &rts, Instant::now());
        let ratio = body_width(&b) as f32 / body_width(&a) as f32;
        assert!((ratio - 2.4).abs() < 0.15, "the close-up zooms 2.4 times: {ratio}");
        assert!(red(px(&b, 0.38, 0.45)) && !red(px(&a, 0.38, 0.45)));
        assert!(b.data.chunks(4).all(|p| p[3] == 255), "no edge of the set shows when zoomed");
    }

    /// Each frame of a move is a little closer than the last, with no jump,
    /// and the last one is the preset itself.
    #[test]
    fn a_camera_move_passes_smoothly_through_the_views_between() {
        let (mut s, rts) = set_desk(0);
        let (mut close, _) = set_desk(2);
        let target = body_width(&set_picture_at(&mut close, &rts, Instant::now()));
        let t0 = Instant::now();
        s.set_camera(2, 2, Some(1000), t0);
        let mut widths = Vec::new();
        for n in 0..=20 {
            let now = t0 + Duration::from_millis(n * 50);
            s.advance(now, 0.05);
            widths.push(body_width(&set_picture_at(&mut s, &rts, now)));
        }
        assert!(s.set_moves.is_empty(), "the move is over");
        assert_eq!(widths[20], target, "{widths:?}");
        for w in widths.windows(2) {
            assert!(w[1] >= w[0], "the camera goes back: {widths:?}");
            assert!(w[1] - w[0] <= 10, "a jump of {} pixels: {widths:?}", w[1] - w[0]);
        }
        // The body grows two pixels at a time, one on each side.
        let largest = widths.windows(2).map(|w| w[1] - w[0]).max().unwrap();
        let (first, last) = (widths[1] - widths[0], widths[20] - widths[19]);
        assert!(first <= 2 && last <= 2 && largest >= 4, "starts and stops gently: {widths:?}");
    }

    /// Eight playing 1080p inputs made one tick in four late, as every card
    /// was redone on it: a round of cards now goes on over several ticks, and
    /// a tick that has spent its budget makes one card, not eight.
    #[test]
    fn a_round_of_input_cards_is_spread_over_ticks() {
        let mut p = Project::blank();
        (p.out_w, p.out_h, p.fps) = (1920, 1080, 25);
        p.inputs = (1..=8).map(|n| Input::new(n, "Caméra", Kind::Bars)).collect();
        let engine = Engine::start(p);
        // Only this test draws the cards: the engine's own loop is stopped.
        engine.quit.store(true, Ordering::Relaxed);
        thread::sleep(Duration::from_millis(300));
        let rts: HashMap<u64, Arc<InputRt>> = (1..=8).map(|id| (id, engine.rt(id).unwrap())).collect();
        let cards = || engine.thumb_clock.load(Ordering::Relaxed);
        let mut m = Mixer::default();
        let mut round = |new_picture: bool, restart: bool, ticks: usize| -> Vec<u64> {
            if restart {
                m.thumb_wait = 0;
            }
            if new_picture {
                rts.values().for_each(|rt| {
                    rt.publish_nv12(Nv12::new(1920, 1080));
                });
            }
            let plan = engine.state.lock().unwrap().plan(Instant::now(), Vec::new());
            let c = Ctx { plan: &plan, rts: &rts };
            (0..ticks)
                .map(|n| {
                    let before = cards();
                    let t0 = Instant::now();
                    engine.update_thumbs(&mut m, &c, 4, Duration::ZERO);
                    println!("tick {n}: {} cards in {:?}", cards() - before, t0.elapsed());
                    cards() - before
                })
                .collect()
        };
        let first = round(true, true, 12);
        assert!(first.iter().all(|&n| n <= 1), "no tick makes more than one card: {first:?}");
        assert_eq!(first.iter().sum::<u64>(), 8, "every input's card is made in the round: {first:?}");
        assert_eq!(engine.thumbs.lock().unwrap().len(), 8);
        // Nothing moved: a new round has nothing to make.
        assert_eq!(round(false, true, 12).iter().sum::<u64>(), 0);
        // A round left unfinished goes on where it stopped, and starts again.
        let part = round(true, true, 3);
        assert_eq!(part, [1, 1, 1]);
        let next = round(false, false, 12);
        assert_eq!(next.iter().sum::<u64>(), 5, "the rest of the pictures, none made twice: {next:?}");
    }

    /// With eight inputs and one card per tick a round takes eight ticks,
    /// longer than the four between rounds at 25 fps: a round must not start
    /// again before it ends, and each card is then redone once per round.
    #[test]
    fn a_round_of_input_cards_is_not_restarted_before_it_ends() {
        let mut p = Project::blank();
        (p.out_w, p.out_h, p.fps) = (1920, 1080, 25);
        p.inputs = (1..=8).map(|n| Input::new(n, "Caméra", Kind::Bars)).collect();
        let engine = Engine::start(p);
        engine.quit.store(true, Ordering::Relaxed);
        thread::sleep(Duration::from_millis(300));
        let rts: HashMap<u64, Arc<InputRt>> = (1..=8).map(|id| (id, engine.rt(id).unwrap())).collect();
        let stamps = || -> HashMap<u64, u64> {
            engine.thumbs.lock().unwrap().iter().map(|(id, (stamp, _))| (*id, *stamp)).collect()
        };
        let mut m = Mixer::default();
        let mut made: Vec<Vec<u64>> = Vec::new();
        let mut left = Vec::new();
        for _ in 0..32 {
            // Every picture is new on every tick, so every card is due.
            rts.values().for_each(|rt| {
                rt.publish_nv12(Nv12::new(1920, 1080));
            });
            let plan = engine.state.lock().unwrap().plan(Instant::now(), Vec::new());
            let c = Ctx { plan: &plan, rts: &rts };
            let (before, was) = (stamps(), m.thumb_left);
            engine.update_thumbs(&mut m, &c, 4, Duration::ZERO);
            let after = stamps();
            let mut ids: Vec<u64> =
                after.iter().filter(|(id, s)| before.get(id) != Some(s)).map(|(id, _)| *id).collect();
            ids.sort();
            made.push(ids);
            // A round in progress only goes down, until it has ended.
            left.push((was, m.thumb_left));
        }
        assert!(made.iter().all(|ids| ids.len() == 1), "one card on each tick: {made:?}");
        for (was, now) in &left {
            assert!(*was == 0 || now < was, "a round restarted before it ended: {left:?}");
        }
        for round in made.chunks(8) {
            let mut ids: Vec<u64> = round.iter().map(|ids| ids[0]).collect();
            ids.sort();
            assert_eq!(ids, (1..=8).collect::<Vec<u64>>(), "each card once per round: {made:?}");
        }
    }
}
