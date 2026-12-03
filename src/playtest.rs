//! Second half of `--selftest`: everything with a timeline, on real files
//! decoded by real ffmpeg. Each step states what a person would expect.

use crate::clock;
use crate::decode::Hardware;
use crate::engine::Engine;
use crate::frame::Frame;
use crate::functions::Args;
use crate::model::*;
use crate::output::{Encoder, Spec, Target};
use crate::playback;
use crate::replay::{Camera, ReplayState};
use crate::sources::{self, InputRt, ffmpeg};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

/// What an ffmpeg built without the card's accelerator is asked for.
const MISSING_CARD: Hardware = &["-hwaccel", "absent"];

pub(crate) fn make(args: &[&str], out: &str) -> Result<String, String> {
    let done = ffmpeg()
        .arg("-y")
        .args(args)
        .arg(out)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| e.to_string())?;
    if done.success() { Ok(out.to_string()) } else { Err(format!("impossible de créer {out}")) }
}

fn clip(dir: &str, name: &str, seconds: u32) -> Result<String, String> {
    let picture = format!("testsrc2=size=320x180:rate=30:duration={seconds}");
    let sound = format!("sine=frequency=440:duration={seconds}");
    let args = [
        "-f",
        "lavfi",
        "-i",
        &picture,
        "-f",
        "lavfi",
        "-i",
        &sound,
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
    ];
    make(&args, &format!("{dir}/{name}.mp4"))
}

/// A small DVD-Video made from generated media: title 1 is three two-second
/// chapters, red, green then blue, over a tone; title 2 is two seconds of
/// white. None when ffmpeg, dvdauthor or ffmpeg's dvdvideo demuxer is missing, as
/// neither comes with LiveCraft.
pub(crate) fn dvd_fixture(dir: &str) -> Result<Option<String>, String> {
    // A missing program is a reason to skip, not a failure: CI has no ffmpeg.
    let Ok(demuxers) = ffmpeg().arg("-demuxers").stderr(Stdio::null()).output() else {
        return Ok(None);
    };
    let has_dvdauthor =
        Command::new("dvdauthor").arg("-h").stdout(Stdio::null()).stderr(Stdio::null()).status();
    if !String::from_utf8_lossy(&demuxers.stdout).contains(" dvdvideo ") || has_dvdauthor.is_err() {
        return Ok(None);
    }
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let colours = "color=c=red:s=720x576:r=25:d=2[a];color=c=lime:s=720x576:r=25:d=2[b];\
                   color=c=blue:s=720x576:r=25:d=2[c];[a][b][c]concat=n=3";
    // A picture group every 0.4 s lets each chapter start exactly on its colour.
    let dvd = ["-target", "pal-dvd", "-g", "10", "-b:v", "1500k"];
    let tone = "sine=frequency=440:duration=6";
    let mut args = vec!["-f", "lavfi", "-i", colours, "-f", "lavfi", "-i", tone];
    args.extend(dvd);
    let first = make(&args, &format!("{dir}/chapitres.mpg"))?;
    let white = "color=c=white:s=720x576:r=25:d=2";
    let mut args = vec!["-f", "lavfi", "-i", white, "-f", "lavfi", "-i", "sine=frequency=880:duration=2"];
    args.extend(dvd);
    let second = make(&args, &format!("{dir}/blanc.mpg"))?;
    let disc = format!("{dir}/disque");
    let _ = std::fs::remove_dir_all(&disc);
    for step in [vec!["-t", "-c", "0,2,4", first.as_str()], vec!["-t", second.as_str()], vec!["-T"]] {
        let done = Command::new("dvdauthor")
            .env("VIDEO_FORMAT", "PAL")
            .arg("-o")
            .arg(&disc)
            .args(step)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| e.to_string())?;
        if !done.success() {
            return Err("dvdauthor n'a pas pu créer le DVD d'essai".into());
        }
    }
    Ok(Some(disc))
}

/// The colour in the middle of the latest picture.
pub(crate) fn centre(rt: &InputRt) -> [u8; 3] {
    rt.latest().map_or([0; 3], |f| {
        let i = (f.h / 2 * f.w + f.w / 2) * 4;
        [f.data[i], f.data[i + 1], f.data[i + 2]]
    })
}

pub(crate) fn near(a: [u8; 3], b: [u8; 3]) -> bool {
    a.iter().zip(b).all(|(x, y)| x.abs_diff(y) < 60)
}

pub(crate) const RED: [u8; 3] = [255, 0, 0];
pub(crate) const GREEN: [u8; 3] = [0, 255, 0];
pub(crate) const BLUE: [u8; 3] = [0, 0, 255];

pub(crate) fn until(seconds: f32, what: &str, mut done: impl FnMut() -> bool) -> Result<(), String> {
    let end = Instant::now() + Duration::from_secs_f32(seconds);
    while !done() {
        if Instant::now() > end {
            return Err(format!("attendu sans succès : {what}"));
        }
        sleep(Duration::from_millis(15));
    }
    Ok(())
}

fn pos(rt: &InputRt) -> u64 {
    rt.pos_ms.load(Ordering::Relaxed)
}

fn done(rt: &InputRt) -> u64 {
    rt.completions.load(Ordering::Relaxed)
}

fn on_card(rt: &InputRt) -> bool {
    rt.hardware.load(Ordering::Relaxed)
}

/// Like a driver crash taking the decoder down with it.
fn crash_decoders(rt: &InputRt) {
    for pid in rt.child_ids() {
        let _ = Command::new("taskkill").args(["/T", "/F", "/PID", &pid.to_string()]).output();
    }
}

/// Sends a live stream over UDP, which a receiver can join and leave. It
/// carries sound: a network input fails on a stream without any.
fn udp_sender(port: u16) -> Result<Child, String> {
    ffmpeg()
        .args(["-re", "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30"])
        .args(["-re", "-f", "lavfi", "-i", "sine=frequency=440"])
        .args(["-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency", "-g", "15"])
        .args(["-c:a", "aac", "-f", "mpegts"])
        .arg(format!("udp://127.0.0.1:{port}?pkt_size=1316"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())
}

/// A live SRT stream waiting for a caller on `port`, as a network camera or
/// an encoder in listener mode offers one.
fn srt_sender(port: u16) -> Result<Child, String> {
    ffmpeg()
        .args(["-re", "-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30"])
        .args(["-re", "-f", "lavfi", "-i", "sine=frequency=440"])
        .args(["-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency", "-g", "15"])
        .args(["-c:a", "aac", "-f", "mpegts"])
        .arg(format!("srt://127.0.0.1:{port}?mode=listener"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())
}

fn free_udp_port() -> Result<u16, String> {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    Ok(socket.local_addr().map_err(|e| e.to_string())?.port())
}

fn stop(mut child: Child) {
    crate::platform::end_process_tree(&mut child);
    let _ = child.wait();
}

struct Desk {
    engine: Arc<Engine>,
}

impl Desk {
    fn add(&self, name: &str, kind: Kind) -> Result<(u64, Arc<InputRt>), String> {
        let id = self.engine.new_id();
        self.engine.add_input(Input::new(id, name, kind));
        let rt = self.engine.rt(id).ok_or("entrée absente")?;
        Ok((id, rt))
    }

    fn call(&self, function: &str, input: &str, value: &str) -> Result<(), String> {
        self.engine.call(function, &Args::new().input(input).value(value))
    }

    fn marks(&self, path: &str) -> Result<(), String> {
        let kind = Kind::Video { path: path.into(), looped: false, mark_in: 1000, mark_out: 2000, rate: 1.0 };
        let (_, rt) = self.add("Marques", kind)?;
        until(5.0, "première image avec marques", || rt.seq() >= 1)?;
        if pos(&rt) != 1000 || rt.is_playing() {
            return Err(format!("doit attendre au point d'entrée, pas à {}", pos(&rt)));
        }
        self.call("Play", "Marques", "")?;
        until(5.0, "fin au point de sortie", || done(&rt) == 1)?;
        if rt.is_playing() || !(1000..=2300).contains(&pos(&rt)) {
            return Err(format!("arrêt au mauvais endroit : {}", pos(&rt)));
        }
        self.call("Restart", "Marques", "")?;
        until(3.0, "retour au point d'entrée", || pos(&rt) == 1000)?;
        if rt.is_playing() {
            return Err("revenir au début ne doit pas relancer la lecture".into());
        }
        self.call("Play", "Marques", "")?;
        until(5.0, "seconde lecture", || done(&rt) == 2)
    }

    fn resume(&self, path: &str) -> Result<(), String> {
        let kind = Kind::Video { path: path.into(), looped: false, mark_in: 0, mark_out: 0, rate: 1.0 };
        let (id, rt) = self.add("Reprise", kind)?;
        until(5.0, "première image", || rt.seq() >= 1)?;
        self.call("Play", "Reprise", "")?;
        until(5.0, "lecture", || pos(&rt) >= 800)?;
        self.call("Pause", "Reprise", "")?;
        sleep(Duration::from_millis(100));
        let stood = pos(&rt);
        self.engine.restart_input(id, true);
        let rt = self.engine.rt(id).ok_or("entrée absente")?;
        until(5.0, "image après réglage", || rt.seq() >= 1)?;
        if rt.is_playing() || pos(&rt).abs_diff(stood) > 100 {
            return Err(format!("un réglage a déplacé la lecture : {stood} puis {}", pos(&rt)));
        }
        self.call("SetPosition", "Reprise", "3000")?;
        until(3.0, "déplacement en pause", || pos(&rt) == 3000)?;
        sleep(Duration::from_millis(200));
        if rt.is_playing() || pos(&rt) != 3000 {
            return Err("déplacer en pause doit rester en pause".into());
        }
        self.call("Play", "Reprise", "")?;
        until(4.0, "fin du fichier", || done(&rt) == 1)?;
        self.call("SetPosition", "Reprise", "500")?;
        until(3.0, "repérage après la fin", || pos(&rt) == 500)?;
        sleep(Duration::from_millis(200));
        if rt.is_playing() {
            return Err("repérer après la fin ne doit pas relancer".into());
        }
        Ok(())
    }

    fn looping(&self, path: &str) -> Result<(), String> {
        let kind = Kind::Video { path: path.into(), looped: true, mark_in: 0, mark_out: 0, rate: 1.0 };
        let (_, rt) = self.add("Boucle", kind)?;
        until(5.0, "durée connue", || rt.dur_ms.load(Ordering::Relaxed) > 0)?;
        self.call("Play", "Boucle", "")?;
        sleep(Duration::from_millis(2500));
        let dur = rt.dur_ms.load(Ordering::Relaxed);
        if !rt.is_playing() || done(&rt) != 0 || pos(&rt) > dur {
            return Err(format!("boucle : position {} sur {dur}", pos(&rt)));
        }
        Ok(())
    }

    fn list(&self, short: &str) -> Result<(), String> {
        let item = |path: &str| ListItem { path: path.into(), enabled: true };
        let items = vec![item(short), item("C:/introuvable/absent.mp4"), item(short)];
        let kind = Kind::List { items, auto_next: true, auto_first: false, looped: false, shuffle: false };
        let (_, rt) = self.add("Liste", kind)?;
        until(5.0, "première image de liste", || rt.seq() >= 1)?;
        self.call("Play", "Liste", "")?;
        until(8.0, "fin de liste malgré un fichier absent", || done(&rt) == 1)?;
        if rt.is_playing() {
            return Err("la liste doit s'arrêter à sa fin".into());
        }
        self.call("SelectIndex", "Liste", "3")?;
        until(3.0, "choix d'un élément après la fin", || rt.item.load(Ordering::Relaxed) == 2)
    }

    fn audio(&self, dir: &str) -> Result<(), String> {
        let wav = make(&["-f", "lavfi", "-i", "sine=frequency=440:duration=1"], &format!("{dir}/son.wav"))?;
        let (_, rt) = self.add("Son", Kind::AudioFile { path: wav, looped: false })?;
        sleep(Duration::from_millis(300));
        self.call("Play", "Son", "")?;
        until(2.0, "niveau du son", || rt.peak() > 0.0)?;
        until(4.0, "fin du son", || done(&rt) == 1)?;
        if rt.is_playing() {
            return Err("le son doit s'arrêter à sa fin".into());
        }
        Ok(())
    }

    fn countdown(&self) -> Result<(), String> {
        let kind = Kind::Title {
            text: String::new(),
            sub: String::new(),
            style: TitleStyle::Countdown,
            color: [255, 255, 255],
            accent: [0, 0, 0],
            ticker_speed: 4.0,
            countdown_ms: 800,
            font: String::new(),
            size: 0.0,
            presets: Vec::new(),
            data: None,
        };
        let (_, rt) = self.add("Décompte", kind)?;
        until(3.0, "compte à rebours affiché", || rt.seq() >= 1)?;
        if rt.is_playing() {
            return Err("un compte à rebours attend son départ".into());
        }
        self.call("StartCountdown", "Décompte", "")?;
        until(3.0, "fin du compte", || done(&rt) == 1)?;
        self.call("StartCountdown", "Décompte", "")?;
        until(3.0, "second compte", || done(&rt) == 2)
    }

    /// Two moving pages in one browser: both draw, and the one nobody sees
    /// only keeps its card fed.
    fn web_pages(&self) -> Result<(), String> {
        crate::browser::find_browser().ok_or("Edge ou Chrome introuvable")?;
        let page = "data:text/html,<body style='margin:0'><div id=a style='width:100vw;height:100vh'></div>\
            <script>let n=0;setInterval(()=>{a.style.background='rgb('+(n++%25200+40)+',40,40)'},33)</script>";
        let kind = || Kind::Browser { url: page.into(), alpha: false };
        let (_, seen) = self.add("Page vue", kind())?;
        let (_, hidden) = self.add("Page cachée", kind())?;
        self.call("CutDirect", "Page vue", "")?;
        until(20.0, "les deux pages", || seen.seq() >= 2 && hidden.seq() >= 2)?;
        let (a, b) = (seen.seq(), hidden.seq());
        sleep(Duration::from_secs(3));
        let (a, b) = (seen.seq() - a, hidden.seq() - b);
        if a < 15 {
            return Err(format!("page à l'antenne trop lente : {a} images en 3 s"));
        }
        if !(2..=10).contains(&b) {
            return Err(format!("page cachée : {b} images en 3 s, attendu environ 6"));
        }
        Ok(())
    }

    /// The bug that started this: off, then on, must be the same input.
    fn overlay(&self) -> Result<(), String> {
        let id = self.engine.state.lock().unwrap().project.inputs.first().map(|i| i.id).ok_or("vide")?;
        self.call("OverlayInput1In", "1", "")?;
        let on = || self.engine.state.lock().unwrap().project.overlays[0];
        until(2.0, "incrustation visible", || on() == Some(id))?;
        self.call("OverlayInput1Out", "", "")?;
        until(2.0, "incrustation retirée", || on().is_none())?;
        self.call("PreviewInput", "2", "")?;
        self.call("OverlayInput1Last", "", "")?;
        until(2.0, "incrustation rappelée", || on() == Some(id))
    }

    /// A heavy file shows at once in software, moves to the graphics card
    /// while cued, and when the card's decoder dies mid-file, software carries
    /// on from the same place to the end.
    fn card_crash(&self, heavy: &str) -> Result<(), String> {
        let kind = Kind::Video { path: heavy.into(), looped: false, mark_in: 0, mark_out: 0, rate: 1.0 };
        let (id, rt) = self.add("Lourd", kind)?;
        until(5.0, "première image du fichier lourd", || rt.seq() >= 1)?;
        until(10.0, "un fichier 1440p60 passe sur la carte graphique", || on_card(&rt))?;
        let cued = rt.seq();
        until(10.0, "image venue de la carte", || rt.seq() > cued)?;
        self.call("Play", "Lourd", "")?;
        until(5.0, "lecture sur la carte", || pos(&rt) >= 1000)?;
        let crashed_at = pos(&rt);
        crash_decoders(&rt);
        until(10.0, "fin du fichier malgré la panne", || done(&rt) == 1)?;
        let (end, on) = (pos(&rt), on_card(&rt));
        self.engine.close_input(id);
        if on || end < 2700 {
            return Err(format!(
                "carte en panne à {crashed_at} ms : le logiciel doit finir le fichier, arrêt à {end} ms"
            ));
        }
        Ok(())
    }

    /// An ffmpeg that cannot open the card still plays the file, in software.
    fn card_missing_for_file(&self, heavy: &str) -> Result<(), String> {
        until(10.0, "fichier lourd reconnu", || crate::decode::verdict(heavy) == Some(true))?;
        let rt = InputRt::new(false, true);
        let (worker, spec) = (rt.clone(), playback::Spec::file(heavy.into(), false, 0, 0, 1.0, false));
        thread::spawn(move || playback::run_file(&worker, spec, 640, 360, 30, Some(MISSING_CARD)));
        let played = until(10.0, "fichier lu sans la carte", || done(&rt) == 1);
        let (on, status) = (on_card(&rt), rt.status());
        rt.shutdown();
        played?;
        if on || status.is_some() {
            return Err(format!(
                "sans la carte, le logiciel doit prendre le relais sans erreur : {status:?}"
            ));
        }
        Ok(())
    }

    /// A card that fails on the damaged tail of a file, after showing all of
    /// it, hands over to software at the very end: the file is finished, not
    /// "cannot be played", so lists go on and loops loop.
    fn card_tail(&self, short: &str) -> Result<(), String> {
        let spec = playback::Spec::file(short.into(), false, 0, 0, 1.0, false);
        let rt = InputRt::new(false, false);
        let ended = playback::resumes_to_the_end(&rt, &spec, 60_000, 640, 360);
        let status = rt.status();
        if !ended || status.is_some() {
            return Err(format!("fin de fichier après la carte : terminé attendu, état {status:?}"));
        }
        Ok(())
    }

    /// The same for a live stream.
    fn card_missing_for_stream(&self) -> Result<(), String> {
        let port = free_udp_port()?;
        let sender = udp_sender(port)?;
        let rt = InputRt::new(false, true);
        let worker = rt.clone();
        let args = vec!["-i".to_string(), format!("udp://127.0.0.1:{port}")];
        thread::spawn(move || sources::run_capture(&worker, args, 640, 360, 30, Some(MISSING_CARD)));
        // Each try listens for five seconds before it knows what the stream holds.
        let shown = until(30.0, "flux reçu sans la carte", || rt.seq() >= 10);
        let on = on_card(&rt);
        rt.shutdown();
        stop(sender);
        shown?;
        if on {
            return Err("sans la carte, un flux doit passer en logiciel".into());
        }
        Ok(())
    }

    /// A stream on the card that goes quiet while ffmpeg still runs, as a
    /// failing decoder can, is handed to software.
    fn card_stall(&self) -> Result<(), String> {
        let port = free_udp_port()?;
        let sender = udp_sender(port)?;
        let kind = Kind::Network { url: format!("udp://127.0.0.1:{port}"), buffer_ms: 0 };
        let (id, rt) = self.add("Flux", kind)?;
        let on_air = until(30.0, "flux sur la carte", || rt.seq() >= 10 && on_card(&rt));
        stop(sender);
        on_air?;
        let at_stop = rt.seq();
        let swapped = until(12.0, "passage en logiciel après le silence", || !on_card(&rt));
        if swapped.is_err() {
            eprintln!("card_stall: seq {at_stop} -> {}, status {:?}", rt.seq(), rt.status());
        }
        swapped?;
        let seen = rt.seq();
        let sender = udp_sender(port)?;
        let back = until(30.0, "flux repris en logiciel", || rt.seq() >= seen + 10);
        stop(sender);
        let on = on_card(&rt);
        self.engine.close_input(id);
        back?;
        if on {
            return Err("un flux muet sur la carte doit rester en logiciel".into());
        }
        Ok(())
    }

    /// A stream that cannot be reached is not the card's fault: after one
    /// try in software, the card gets it back.
    fn card_not_blamed(&self) -> Result<(), String> {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .map_err(|e| e.to_string())?;
        let kind = Kind::Network { url: format!("tcp://{port}"), buffer_ms: 0 };
        let (id, rt) = self.add("Injoignable", kind)?;
        let steps = until(5.0, "essai sur la carte", || on_card(&rt))
            .and_then(|()| until(15.0, "essai en logiciel", || !on_card(&rt)))
            .and_then(|()| until(15.0, "retour à la carte", || on_card(&rt)));
        self.engine.close_input(id);
        steps
    }

    /// A DVD plays with picture and sound, and its chapters answer the same
    /// functions as remote control.
    fn dvd(&self, dir: &str) -> Result<&'static str, String> {
        let Some(disc) = dvd_fixture(&format!("{dir}/dvd"))? else {
            return Ok("DVD ignoré (dvdauthor ou le démultiplexeur dvdvideo de ffmpeg manque)");
        };
        let (_, rt) = self.add("DVD", Kind::Dvd { path: disc, title: 1 })?;
        until(10.0, "titres du DVD", || rt.titles.lock().unwrap().len() == 2)?;
        until(10.0, "première image rouge", || near(centre(&rt), RED))?;
        until(3.0, "trois chapitres", || rt.items.load(Ordering::Relaxed) == 3)?;
        if rt.is_playing() {
            return Err("un DVD attend qu'on lance la lecture".into());
        }
        self.call("Play", "DVD", "")?;
        until(3.0, "son du DVD", || rt.peak() > 0.0)?;
        let shown: &InputRt = &rt;
        let chapter = |n: u64, colour: [u8; 3]| {
            move || shown.item.load(Ordering::Relaxed) == n && near(centre(shown), colour)
        };
        self.call("NextItem", "DVD", "")?;
        until(5.0, "chapitre 2 en vert", chapter(1, GREEN))?;
        if !self.engine.xml_state().contains("selectedIndex=\"2\"") {
            return Err("l'état distant doit donner le chapitre 2".into());
        }
        self.call("NextItem", "DVD", "")?;
        until(5.0, "chapitre 3 en bleu", chapter(2, BLUE))?;
        self.call("PreviousItem", "DVD", "")?;
        until(5.0, "retour au chapitre 2", chapter(1, GREEN))?;
        self.call("SelectIndex", "DVD", "1")?;
        until(5.0, "chapitre 1 choisi", chapter(0, RED))?;
        self.call("SelectIndex", "DVD", "3")?;
        until(6.0, "fin du titre", || done(&rt) == 1)?;
        Ok("DVD")
    }

    /// A presenter filmed on green, keyed into a set on air, then the camera
    /// sent to the close-up by name: the output glides there over many
    /// frames, and the green never shows.
    fn virtual_set(&self, dir: &str) -> Result<(), String> {
        let args = [
            "-f",
            "lavfi",
            "-i",
            "color=c=0x00ff00:size=640x360:rate=30:duration=2",
            "-vf",
            "drawbox=x=256:y=72:w=128:h=288:color=0xC81E1E:t=fill",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
        ];
        let path = make(&args, &format!("{dir}/fond-vert.mp4"))?;
        let kind = Kind::Video { path, looped: true, mark_in: 0, mark_out: 0, rate: 1.0 };
        let (person, _) = self.add("Présentateur", kind)?;
        if let Some(i) = self.engine.state.lock().unwrap().input_mut(person) {
            i.key.mode = KeyMode::Chroma;
        }
        let set = self.engine.new_id();
        let layers = vec![Layer::new(person, crate::sets::presenter_spot(0))];
        let input = Input::new(set, "Plateau", crate::sets::new_set(SetLook::Studio)).with_layers(layers);
        self.engine.add_input(input);
        self.call("CutDirect", "Plateau", "")?;
        let at = |f: &crate::frame::Frame, x: f32, y: f32| {
            let i = (((y * f.h as f32) as usize) * f.w + (x * f.w as f32) as usize) * 4;
            [f.data[i], f.data[i + 1], f.data[i + 2]]
        };
        let red = |p: [u8; 3]| p[0] > 150 && p[1] < 90 && p[2] < 90;
        let width = || {
            let f = self.engine.program.lock().unwrap().clone();
            (0..f.w).filter(|&x| red(at(&f, (x as f32 + 0.5) / f.w as f32, 0.5))).count()
        };
        // The overlay step before leaves a full-frame overlay on air.
        self.call("OverlayInputAllOff", "", "")?;
        until(5.0, "présentateur incrusté au direct", || (60..=90).contains(&width()))
            .map_err(|e| format!("{e}, largeur {}", width()))?;
        let f = self.engine.program.lock().unwrap().clone();
        for x in [0.3, 0.4, 0.6, 0.7] {
            let p = at(&f, x, 0.5);
            if p[1] > 200 && p[0] < 80 {
                return Err(format!("fond vert visible autour du présentateur : {p:?}"));
            }
        }
        let wide = width();
        self.call("VirtualSet", "Plateau", "Gros plan")?;
        let mut seen = vec![wide];
        until(4.0, "gros plan au direct", || {
            let w = width();
            if seen.last() != Some(&w) {
                seen.push(w);
            }
            w >= wide * 2
        })?;
        if seen.len() < 8 {
            return Err(format!("mouvement de caméra saccadé : {seen:?}"));
        }
        Ok(())
    }
}

/// A tick's number in its colour: six levels per channel survive encoding.
fn numbered(n: u32, w: usize, h: usize) -> Arc<Frame> {
    let level = |k: u32| (20 + 40 * (k % 6)) as u8;
    Arc::new(Frame::solid(w, h, [level(n), level(n / 6), level(n / 36)]))
}

fn number_of(f: &Frame) -> u32 {
    let at = (f.h / 2 * f.w + f.w / 2) * 4;
    let level = |v: u8| ((v as f32 - 20.0) / 40.0).round().clamp(0.0, 5.0) as u32;
    level(f.data[at]) + 6 * level(f.data[at + 1]) + 36 * level(f.data[at + 2])
}

/// Plays a marked moment to its end and returns the tick shown by each
/// picture, in order.
fn watch(player: &InputRt, r: &ReplayState, index: usize) -> Result<Vec<u32>, String> {
    let play = r.clip_of(index).ok_or("moment de ralenti absent")?;
    let (before, mut seq) = (done(player), player.seq());
    let mut seen = Vec::new();
    *player.replay.lock().unwrap() = Some(play);
    player.playing.store(true, Ordering::Relaxed);
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        let finished = done(player) != before;
        if player.seq() != seq {
            seq = player.seq();
            if let Some(f) = player.latest() {
                seen.push(number_of(&f));
            }
        }
        if finished {
            return Ok(seen);
        }
        if Instant::now() > end {
            return Err("le ralenti ne finit pas".into());
        }
        sleep(Duration::from_millis(3));
    }
}

/// Pictures lost while recording must not move a replay: a moment plays from
/// the picture on screen at its in mark to the one on screen at its out mark,
/// and a loss holds the picture before it for as long as the show did.
fn replay_marks(dir: &str) -> Result<(), String> {
    let (w, h, fps) = (320, 180, 30);
    let path = format!("{dir}/ralenti-pertes.ts");
    let target = Target::Growing(path.clone());
    let (label, codec, audio) = ("Ralenti".to_string(), "libx264".to_string(), AudioPick::MASTER);
    let encoder = Encoder::start(Spec {
        label,
        target,
        codec,
        w,
        h,
        fps,
        every: 1,
        kbps: 4000,
        quality: None,
        audio_kbps: 128,
        audio,
    })?;
    let mut r = ReplayState::default();
    r.speed = 0.5;
    r.begin(vec![Camera { input: 0, name: "Pertes".into(), path, encoder }]);
    let player = crate::sources::start(&Input::new(1, "Ralenti", Kind::Replay), w, h, fps, false);
    let steps = (|| {
        let cam = &r.cams[0].encoder;
        let beat = Duration::from_secs_f64(1.0 / fps as f64);
        let silence = vec![0i16; 2 * 48_000 / fps as usize];
        // ffmpeg keeps nothing sent before it is ready.
        let ready = Instant::now() + Duration::from_secs(15);
        while cam.pictures().lock().unwrap().first().is_none() {
            if Instant::now() > ready {
                return Err("le ralenti n'enregistre rien".to_string());
            }
            let at = clock::now();
            cam.push_video(numbered(0, w, h), at);
            cam.push_audio(silence.clone(), at);
            sleep(beat);
        }
        // Ticks 30 to 49 lose their pictures and tick 50 comes 0.3 s late:
        // the encoder repeats the picture it has for the ticks it got nothing
        // for. Each tick stands for its time on the clock, as the mixer's do.
        let mut taken = vec![Instant::now(); 141];
        let mut next = clock::now();
        for n in 1..=140u32 {
            let late = if n == 50 { Duration::from_millis(300) } else { Duration::ZERO };
            next += (beat + late).as_nanos() as u64;
            sleep(clock::instant(next).saturating_duration_since(Instant::now()));
            taken[n as usize] = clock::instant(next);
            if !(30..50).contains(&n) {
                cam.push_video(numbered(n, w, h), next);
            }
            cam.push_audio(silence.clone(), next);
        }
        let between = |n: usize| taken[n] + (taken[n + 1] - taken[n]) / 2;
        r.mark(between(70), between(100));
        r.mark(between(20), between(60));
        until(5.0, "lecteur de ralenti prêt", || player.seq() >= 1)?;

        let quiet = watch(&player, &r, 0)?;
        if quiet.first() != Some(&70) || quiet.last() != Some(&100) {
            return Err(format!(
                "ralenti marqué de 70 à 100, montre {:?} à {:?}",
                quiet.first(),
                quiet.last()
            ));
        }
        let lossy = watch(&player, &r, 1)?;
        if lossy.first() != Some(&20) || lossy.last() != Some(&60) {
            return Err(format!(
                "ralenti marqué de 20 à 60, montre {:?} à {:?}",
                lossy.first(),
                lossy.last()
            ));
        }
        // 20 lost ticks and 0.3 s late, at half speed: about 58 pictures.
        let held = lossy.iter().filter(|n| **n == 29).count();
        if held < 30 {
            return Err(format!("les images perdues ne durent que {held} images au ralenti"));
        }
        Ok(())
    })();
    player.shutdown();
    for c in std::mem::take(&mut r.cams) {
        c.encoder.finish(Duration::from_secs(5));
    }
    steps
}

/// An output fed from the moment it is started, as the loops feed it, takes
/// its pictures at once. ffmpeg analyses each input before it opens the next,
/// and the sound comes first: left to probe the live sound, it read 4 s of it
/// before the first picture, so every file began with 4 s of one picture and
/// every stream with its sound 3.5 s late. Waiting for the first picture
/// before measuring, as the other checks do, hides it: that picture is only
/// taken once the stall is over.
fn prompt_start(dir: &str) -> Result<String, String> {
    let (w, h, fps) = (320, 180, 25);
    let target = Target::File { path: format!("{dir}/depart.mkv"), split_minutes: 0 };
    let (label, codec, audio) = ("Départ".to_string(), "libx264".to_string(), AudioPick::MASTER);
    let encoder = Encoder::start(Spec {
        label,
        target,
        codec,
        w,
        h,
        fps,
        kbps: 2000,
        audio_kbps: 128,
        audio,
        every: 1,
        quality: None,
    })?;
    let block = vec![0i16; 2 * 48_000 / fps as usize];
    let frame_ns = clock::NS / fps as u64;
    // Long enough for ffmpeg to start and the old stall to end well inside it.
    let begin = clock::now();
    for n in 0..7 * fps as u64 {
        let at = begin + n * frame_ns;
        sleep(clock::instant(at).saturating_duration_since(Instant::now()));
        encoder.push_audio(block.clone(), at);
        encoder.push_video(numbered(n as u32, w, h), at);
    }
    let repeated = encoder.repeated.load(Ordering::Relaxed);
    let dropped = encoder.dropped.load(Ordering::Relaxed);
    let taken = encoder.pictures().lock().unwrap().first().is_some();
    let failure = encoder.failure();
    let closed = encoder.finish(Duration::from_secs(10));
    if let Some(why) = failure {
        return Err(format!("la sortie au départ échoue : {why}"));
    }
    if !taken {
        return Err("la sortie au départ ne prend aucune image".into());
    }
    // Half a second is what a stream keeps of any stall before cutting it.
    // Repeats are only counted once the stall is over: one lasting longer
    // than the feed shows as pictures lost to the full queue instead.
    let most = (fps / 2) as u64;
    if repeated > most || dropped > most {
        return Err(format!(
            "une sortie démarre figée : {repeated} images répétées ({} ms), {dropped} perdues",
            repeated * 1000 / fps as u64
        ));
    }
    if !closed {
        return Err("la sortie au départ se ferme mal".into());
    }
    Ok(format!("départ d'une sortie sans attente, {repeated} image(s) répétée(s), {dropped} perdue(s)"))
}

/// A recording stopped while its pictures come late, as from a busy mixer,
/// and its sound early, as the sound loop makes each block at the start of
/// the time it stands for. Cut off at the stop, it had pictures repeated at
/// its end for the sound it already had; it must end on one picture boundary
/// with both, and nothing added.
fn stopped_recording(dir: &str) -> Result<String, String> {
    let (w, h, fps) = (320, 180, 30);
    let target = Target::File { path: format!("{dir}/arret.mp4"), split_minutes: 0 };
    let (label, codec, audio) = ("Arrêt".to_string(), "libx264".to_string(), AudioPick::MASTER);
    let encoder = Encoder::start(Spec {
        label,
        target,
        codec,
        w,
        h,
        fps,
        every: 1,
        kbps: 2000,
        quality: None,
        audio_kbps: 128,
        audio,
    })?;
    let block = vec![0i16; 2 * 960];
    let (block_ns, frame_ns) = (clock::NS / 50, clock::NS / fps as u64);
    // Two pictures' time: a mixer this late was seen on a busy machine.
    let late = 2 * frame_ns;
    let begin = clock::now();
    let (mut sound_at, mut picture_at, mut n) = (begin, begin, 0);
    // Sends what is due now, and says whether a block of sound went.
    let mut feed = |encoder: &Encoder| {
        let now = clock::now();
        let sent = sound_at <= now;
        while sound_at <= now {
            encoder.push_audio(block.clone(), sound_at);
            sound_at += block_ns;
        }
        while picture_at + late <= now {
            encoder.push_video(numbered(n, w, h), picture_at);
            (n, picture_at) = (n + 1, picture_at + frame_ns);
        }
        sent
    };
    // ffmpeg keeps nothing sent before it is ready.
    let ready = Instant::now() + Duration::from_secs(15);
    while encoder.pictures().lock().unwrap().first().is_none() {
        if Instant::now() > ready {
            return Err("l'enregistrement arrêté n'enregistre rien".into());
        }
        feed(&encoder);
        sleep(Duration::from_millis(1));
    }
    // Stopped just after a block of sound went, when sound is furthest ahead.
    let recorded = Instant::now() + Duration::from_secs(1);
    while !(feed(&encoder) && Instant::now() > recorded) {
        sleep(Duration::from_millis(1));
    }
    encoder.stop();
    until(5.0, "fin de l'enregistrement arrêté", || {
        feed(&encoder);
        encoder.ended()
    })?;
    let padded = encoder.padded.clone();
    if !encoder.finish(Duration::from_secs(10)) {
        return Err("l'enregistrement arrêté se ferme mal".into());
    }
    let pad = (*padded.lock().unwrap()).ok_or("fin de l'enregistrement arrêté non égalisée")?;
    if pad.pictures > 0 || pad.samples > 0 {
        return Err(format!(
            "enregistrement arrêté : image jusqu'à {:.3} s, son jusqu'à {:.3} s, {} image(s) et {} échantillons ajoutés",
            pad.picture_end, pad.sound_end, pad.pictures, pad.samples
        ));
    }
    Ok(format!("arrêt d'un enregistrement aux images en retard, image et son jusqu'à {:.3} s", pad.sound_end))
}

/// Where a file's picture and its sound start, in seconds, from ffprobe.
fn start_times(path: &str) -> Result<(f64, f64), String> {
    let out = ffprobe()
        .args(["-v", "error", "-show_entries", "stream=codec_type,start_time", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .map_err(|e| e.to_string())?;
    let (mut picture, mut sound) = (None, None);
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let (kind, at) = line.trim().split_once(',').unwrap_or_default();
        match (kind, at.parse::<f64>()) {
            ("video", Ok(at)) => picture = picture.or(Some(at)),
            ("audio", Ok(at)) => sound = sound.or(Some(at)),
            _ => {}
        }
    }
    picture.zip(sound).ok_or_else(|| format!("{path} : début de l'image ou du son introuvable"))
}

fn ffprobe() -> Command {
    Command::new(crate::ffmpeg::program("ffprobe"))
}

/// Records a moment with `codec` into `path` and says by how much its
/// picture starts after its sound, in seconds. `None` when this machine
/// cannot start the encoder.
fn start_gap(path: &str, codec: &str) -> Result<Option<f64>, String> {
    let (w, h, fps) = (320, 180, 25);
    let target = Target::File { path: path.into(), split_minutes: 0 };
    let spec = Spec {
        quality: None,
        every: 1,
        label: "Début".into(),
        target,
        codec: codec.into(),
        w,
        h,
        fps,
        kbps: 2000,
        audio_kbps: 128,
        audio: AudioPick::MASTER,
    };
    let encoder = Encoder::start(spec)?;
    let block = vec![0i16; 2 * 48_000 / fps as usize];
    let frame_ns = clock::NS / fps as u64;
    let begin = clock::now();
    let (mut n, mut recorded) = (0u64, None);
    // Fed as the loops feed it, until two seconds after its first picture.
    while recorded.is_none_or(|end| Instant::now() < end) {
        let at = begin + n * frame_ns;
        sleep(clock::instant(at).saturating_duration_since(Instant::now()));
        encoder.push_audio(block.clone(), at);
        encoder.push_video(numbered(n as u32, w, h), at);
        n += 1;
        if recorded.is_none() && encoder.pictures().lock().unwrap().first().is_some() {
            recorded = Some(Instant::now() + Duration::from_secs(2));
        }
        if encoder.failure().is_some() || n > 20 * fps as u64 {
            break;
        }
    }
    let failure = encoder.failure();
    let closed = encoder.finish(Duration::from_secs(10));
    // A hardware encoder is listed by ffmpeg whether or not this machine has
    // the hardware: it fails as it opens, after taking the first picture.
    if failure.is_some() && crate::ffmpeg::capabilities().hardware().iter().any(|c| c == codec) {
        return Ok(None);
    }
    if let Some(why) = failure {
        return Err(format!("{path} : {why}"));
    }
    if !closed {
        return Err(format!("{path} se ferme mal"));
    }
    let (picture, sound) = start_times(path)?;
    // Sound before 0 is the encoder's priming, which players drop: MKV
    // starts AAC at -23 ms and still plays it with the picture.
    Ok(Some(picture - sound.max(0.0)))
}

/// Picture and sound of a recording start together, whatever its encoder and
/// container. Pictures reordered by an encoder (B-frames) start after their
/// sound in a fragmented MP4 or MOV, which has no edit list to say so, and
/// players then showed the picture up to 0.12 s after its sound.
fn even_start(dir: &str) -> Result<String, String> {
    let mut files = vec![("libx264", "mp4"), ("libx264", "mov"), ("libx264", "mkv")];
    let reordering = ["libx265", "h264_nvenc", "hevc_nvenc", "h264_qsv", "hevc_qsv", "h264_amf", "hevc_amf"];
    let listed = &crate::ffmpeg::capabilities().encoders;
    files.extend(reordering.into_iter().filter(|c| listed.iter().any(|e| e == c)).map(|c| (c, "mp4")));
    let (mut said, mut apart) = (Vec::new(), Vec::new());
    for (codec, ext) in files {
        let path = format!("{dir}/debut-{codec}.{ext}");
        let Some(gap) = start_gap(&path, codec)? else {
            said.push(format!("{codec} absent"));
            continue;
        };
        let line = format!("{codec} {ext} {:+.0} ms", gap * 1000.0);
        // Within half a picture: the sound's own first frame is shorter.
        if gap.abs() > 0.02 { apart.push(line) } else { said.push(line) }
    }
    if !apart.is_empty() {
        return Err(format!("image décalée du son au début : {}", apart.join(", ")));
    }
    Ok(format!("début image et son ensemble ({})", said.join(", ")))
}

/// What a network input does as it starts: how long until its first
/// picture, and the most sound it had waiting at once while it was pulled
/// in real time, as the sound loop pulls it, both in milliseconds.
fn network_start_ms(buffer_ms: u32) -> Result<(u64, u64), String> {
    let port = free_udp_port()?;
    let sender = srt_sender(port)?;
    // A live stream is already running when an input is pointed at it.
    sleep(Duration::from_secs(1));
    let url = format!("srt://127.0.0.1:{port}");
    let input = Input::new(1, "Réseau", Kind::Network { url, buffer_ms });
    let begin = Instant::now();
    let rt = sources::start(&input, 320, 180, 25, false);
    let ring = rt.audio.clone().ok_or("entrée réseau sans son")?;
    let (mut picture, mut heard, mut most) = (None, None::<Instant>, 0usize);
    let mut pulled = 0usize;
    let mut out = vec![0f32; 2 * 4800];
    while begin.elapsed() < Duration::from_secs(15) {
        let now = Instant::now();
        if picture.is_none() && rt.seq() > 0 {
            picture = Some(now - begin);
        }
        if heard.is_none() && ring.queued() > 0 {
            heard = Some(now);
        }
        if let Some(from) = heard {
            most = most.max(ring.queued());
            let due = (from.elapsed().as_secs_f64() * 48_000.0) as usize;
            let n = (due - pulled).min(out.len() / 2);
            ring.pull(&mut out[..2 * n]);
            pulled += n;
            // Three seconds of sound show any burst after the start.
            if from.elapsed() > Duration::from_secs(3) && picture.is_some() {
                break;
            }
        }
        sleep(Duration::from_millis(5));
    }
    rt.shutdown();
    stop(sender);
    let picture = picture.ok_or("entrée réseau : aucune image en 15 s")?;
    heard.ok_or("entrée réseau : aucun son en 15 s")?;
    Ok((picture.as_millis() as u64, most as u64 * 1000 / 48_000))
}

/// A network input shows its stream at once, and its sound comes as it is
/// sent. Left to analyse a live stream, ffmpeg read 5 s of it before giving
/// anything, then gave all that sound at once.
fn network_start() -> Result<String, String> {
    let (mut said, mut slow) = (Vec::new(), false);
    // With no buffer ffmpeg drops what it read while analysing; with one it
    // keeps it and gives it all at once. A 5 s analysis filled the input's
    // 1 s of sound and lost the rest; some is always early, as a sender
    // interleaves its sound ahead of its pictures.
    for buffer_ms in [0, 1000] {
        let (picture, sound) = network_start_ms(buffer_ms)?;
        slow |= picture > 2500 || sound >= 990;
        said.push(format!("tampon {buffer_ms} ms : image après {picture} ms, {sound} ms de son d'un coup"));
    }
    if slow {
        return Err(format!("entrée réseau lente à démarrer ({})", said.join(", ")));
    }
    Ok(format!("entrée réseau ({})", said.join(", ")))
}

pub fn check(dir: &str) -> Result<String, String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let long = clip(dir, "long", 4)?;
    let short = clip(dir, "court", 1)?;
    let heavy = make(
        &["-f", "lavfi", "-i", "testsrc2=size=2560x1440:rate=60:duration=3"]
            .into_iter()
            .chain(["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p"])
            .collect::<Vec<_>>(),
        &format!("{dir}/lourd.mp4"),
    )?;
    let mut project = Project::blank();
    project.out_w = 640;
    project.out_h = 360;
    let desk = Desk { engine: Engine::start(project) };
    let steps = (|| {
        desk.marks(&long)?;
        desk.resume(&long)?;
        desk.looping(&short)?;
        desk.list(&short)?;
        desk.audio(dir)?;
        let dvd = desk.dvd(dir)?;
        desk.countdown()?;
        desk.overlay()?;
        // Hardware decoding is Windows only (see `decode::CARD`).
        if crate::decode::CARD.is_some() {
            desk.card_crash(&heavy)?;
            desk.card_missing_for_file(&heavy)?;
            desk.card_tail(&short)?;
            desk.card_missing_for_stream()?;
            desk.card_stall()?;
            desk.card_not_blamed()?;
        }
        desk.virtual_set(dir)?;
        desk.web_pages()?;
        replay_marks(dir)?;
        let start = format!("{}, {}, {}", prompt_start(dir)?, even_start(dir)?, network_start()?);
        Ok((dvd, start, stopped_recording(dir)?))
    })();
    desk.engine.shutdown();
    steps.map(|(dvd, start, stop)| {
        let card = if crate::decode::CARD.is_some() {
            "carte graphique et repli logiciel"
        } else {
            "carte graphique ignorée (Windows seulement)"
        };
        format!(
            "marques, reprise, boucle, liste, son, {dvd}, compte à rebours, incrustation, {card}, plateau virtuel, pages web, ralenti malgré les pertes, {start}, {stop}"
        )
    })
}

#[cfg(test)]
mod tests {
    /// `cargo test prompt_start -- --ignored --nocapture`: the start of an
    /// output alone, without the rest of `--selftest`.
    #[test]
    #[ignore = "measure: needs FFmpeg"]
    fn prompt_start() {
        let dir = std::env::temp_dir().join(format!("livecraft-depart-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let said = super::prompt_start(&dir.to_string_lossy());
        let _ = std::fs::remove_dir_all(&dir);
        println!("{said:?}");
        said.unwrap();
    }

    /// `cargo test even_start -- --ignored --nocapture`: the start of each
    /// recording, without the rest of `--selftest`.
    #[test]
    #[ignore = "measure: needs FFmpeg"]
    fn even_start() {
        let dir = std::env::temp_dir().join(format!("livecraft-debut-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let said = super::even_start(&dir.to_string_lossy());
        let _ = std::fs::remove_dir_all(&dir);
        println!("{said:?}");
        said.unwrap();
    }

    /// `cargo test network_start -- --ignored --nocapture`: the start of a
    /// network input, without the rest of `--selftest`.
    #[test]
    #[ignore = "measure: needs FFmpeg"]
    fn network_start() {
        let said = super::network_start();
        println!("{said:?}");
        said.unwrap();
    }
}

/// How far apart a live network input's picture and sound come out, measured
/// as the sound loop keeps it: the ring pulled in real time through a `Drift`,
/// a block at a time. `cargo test network_av_offset -- --ignored --nocapture`.
#[cfg(test)]
mod timing {
    use super::*;
    use crate::audio::{FRAMES, fill, timed_fill};
    use crate::clock::Drift;
    use crate::playout;

    /// A live SRT stream whose picture goes white and whose sound beeps at
    /// the same moment, for 0.2 s every 2 s.
    fn srt_flash_sender(port: u16) -> Result<Child, String> {
        let rate = seconds("LIVECRAFT_SENDER_FPS", 30);
        let picture = format!(
            "color=c=black:s=640x360:r={rate},drawbox=x=0:y=0:w=640:h=360:c=white:t=fill:enable='lt(mod(t,2),0.2)'"
        );
        let sound = "aevalsrc='sin(2*PI*1000*t)*0.5*lt(mod(t,2),0.2)':s=48000:c=stereo";
        ffmpeg()
            .args(["-re", "-f", "lavfi", "-i", &picture])
            .args(["-re", "-f", "lavfi", "-i", sound])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency", "-g", "15"])
            .args(["-c:a", "aac", "-f", "mpegts"])
            .arg(format!("srt://127.0.0.1:{port}?mode=listener"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())
    }

    /// What one run saw. Only printed: the fields are read through `Debug`.
    #[allow(dead_code)]
    #[derive(Debug)]
    pub struct Measured {
        pub buffer_ms: u32,
        /// Beep heard minus flash seen in ms: mean, least, most, pairs.
        /// Negative: the sound leads the picture.
        pub offset_ms: Option<(f64, f64, f64, usize)>,
        /// Beeps with no flash within a second, not counted above.
        pub rejected: usize,
        /// Pictures a second, over the whole measure.
        pub pictures_per_s: f64,
        /// Time between flashes in s: mean, least, most (2.0 when pictures
        /// keep pace with the sender, with no lag growing).
        pub flash_gap_s: Option<(f64, f64, f64)>,
        /// Time between published pictures in ms: mean, least, most.
        pub picture_gap_ms: Option<(f64, f64, f64)>,
        /// The most latency the input asked for, and pictures it queued at most.
        pub latency_s: f64,
        pub queued_pictures: usize,
        /// Blocks that cut sound, and that played none, after the warm-up.
        pub cuts: usize,
        pub silences: usize,
    }

    /// Runs one input for `warm` then `seconds`, the ring pulled every 20 ms
    /// through the path the sound loop takes for the input (`timed_fill` for a live
    /// network input).
    pub fn measure(buffer_ms: u32, warm: u64, seconds: u64) -> Result<Measured, String> {
        let port = free_udp_port()?;
        let sender = srt_flash_sender(port)?;
        sleep(Duration::from_secs(1));
        let url = format!("srt://127.0.0.1:{port}");
        let input = Input::new(1, "Réseau", Kind::Network { url, buffer_ms });
        let rt = sources::start(&input, 320, 180, 25, false);
        let ring = rt.audio.clone().ok_or("entrée réseau sans son")?;
        let mut drift = Drift::default();
        let (mut raw, mut out) = (vec![0f32; 2 * FRAMES + 2], vec![0f32; 2 * FRAMES]);
        let begin = Instant::now();
        let tick = Duration::from_millis(20);
        let (mut next, mut blocks) = (begin, 0u64);
        let (mut seq, mut bright, mut loud) = (0, false, false);
        let (mut flashes, mut beeps) = (Vec::<f64>::new(), Vec::<f64>::new());
        let mut first_sound = None::<u64>;
        let (mut cut_at, mut quiet_at) = (Vec::<f64>::new(), Vec::<f64>::new());
        let (mut latency, mut queue) = (0f64, 0usize);
        let mut pic_times = Vec::<f64>::new();
        let (mut pictures, mut first_picture) = (0u64, None::<f64>);
        let hard_end = begin + Duration::from_secs(30 + warm + seconds);
        while Instant::now() < hard_end {
            let now = Instant::now();
            let at = (now - begin).as_secs_f64();
            // Pictures are seen as soon as they are published.
            if rt.seq() != seq {
                seq = rt.seq();
                if let Some(f) = rt.latest() {
                    let white = f.data[((f.h / 2) * f.w + f.w / 2) * 4] > 128;
                    if white && !bright {
                        flashes.push(at);
                    }
                    bright = white;
                    if first_sound.is_some() {
                        pictures += 1;
                        pic_times.push(at);
                        first_picture.get_or_insert(at);
                    }
                }
            }
            if now >= next {
                next += tick;
                let late = now.saturating_duration_since(next - tick).as_secs_f64();
                blocks += 1;
                let queued = ring.queued();
                if queued > 0 && first_sound.is_none() {
                    first_sound = Some(blocks);
                }
                let take = match &rt.playout {
                    Some(po) => timed_fill(po, &ring, &mut drift, late, &mut out),
                    None => {
                        let take = drift.take(queued, FRAMES, false);
                        fill(&ring, &take, &mut raw, &mut out);
                        take
                    }
                };
                if take.discard > 0 {
                    cut_at.push(at);
                }
                if take.silence > 0 || take.frames == 0 {
                    quiet_at.push(at);
                }
                if let Some(po) = &rt.playout {
                    let po = po.lock().unwrap();
                    (latency, queue) = (latency.max(po.latency()), queue.max(po.queued()));
                    if blocks % 250 == 0 {
                        println!("  t {at:.0} s: L {:.3} pictures queued {}", po.latency(), po.queued());
                    }
                }
                let loud_now = out.iter().any(|v| v.abs() > 0.1);
                if loud_now && !loud {
                    beeps.push(at);
                }
                loud = loud_now;
                let since = first_sound.map_or(0, |b| blocks - b);
                if since >= 50 * (warm + seconds) && first_sound.is_some() {
                    break;
                }
            }
            sleep(Duration::from_millis(2));
        }
        let end = begin.elapsed().as_secs_f64();
        rt.shutdown();
        stop(sender);
        let first = first_sound.ok_or("entrée réseau : aucun son")?;
        let measured_from = first as f64 * 0.02 + warm as f64;
        // Each beep goes with the flash nearest to it, within a second.
        let (mut offsets, mut rejected) = (Vec::new(), 0);
        for b in beeps.iter().filter(|b| **b > measured_from) {
            match flashes.iter().min_by(|x, y| (*x - b).abs().total_cmp(&(*y - b).abs())) {
                Some(f) if (b - f).abs() < 1.0 => offsets.push((b - f) * 1000.0),
                _ => rejected += 1,
            }
        }
        let stats = |v: &[f64]| {
            let mean = v.iter().sum::<f64>() / v.len() as f64;
            (mean, v.iter().copied().fold(f64::MAX, f64::min), v.iter().copied().fold(f64::MIN, f64::max))
        };
        let offset_ms = (!offsets.is_empty()).then(|| {
            let (mean, least, most) = stats(&offsets);
            (mean, least, most, offsets.len())
        });
        let late: Vec<f64> = flashes.iter().copied().filter(|f| *f > measured_from).collect();
        let gaps: Vec<f64> = late.windows(2).map(|w| w[1] - w[0]).collect();
        let flash_gap_s = (!gaps.is_empty()).then(|| stats(&gaps));
        let span = end - first_picture.unwrap_or(end);
        let pic_gaps: Vec<f64> = pic_times.windows(2).map(|w| (w[1] - w[0]) * 1000.0).collect();
        let picture_gap_ms = (!pic_gaps.is_empty()).then(|| stats(&pic_gaps));
        Ok(Measured {
            buffer_ms,
            offset_ms,
            rejected,
            pictures_per_s: pictures as f64 / span.max(1.0),
            flash_gap_s,
            picture_gap_ms,
            latency_s: latency,
            queued_pictures: queue,
            cuts: cut_at.iter().filter(|a| **a > measured_from).count(),
            silences: quiet_at.iter().filter(|a| **a > measured_from).count(),
        })
    }

    /// A live SRT stream of a 1 kHz tone at -20 dBFS over a small picture,
    /// delivered `ppm` parts per million faster than real time, as a sender
    /// whose clock runs fast does (`-readrate`).
    fn srt_tone_sender(port: u16, ppm: i64) -> Result<Child, String> {
        let rate = format!("{:.6}", 1.0 + ppm as f64 / 1e6);
        ffmpeg()
            .args([
                "-readrate",
                &rate,
                "-readrate_initial_burst",
                "0",
                "-readrate_catchup",
                &rate,
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=30",
            ])
            .args([
                "-readrate",
                &rate,
                "-readrate_initial_burst",
                "0",
                "-readrate_catchup",
                &rate,
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=1000:sample_rate=48000",
            ])
            .args(["-af", "volume=0.8,pan=stereo|c0=c0|c1=c0"])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency", "-g", "15"])
            .args(["-c:a", "aac", "-b:a", "256k", "-f", "mpegts"])
            .arg(format!("srt://127.0.0.1:{port}?mode=listener"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())
    }

    /// Residual power over total power, in dB, of a tone of unknown, slowly
    /// moving frequency near `near` Hz: the best sine (found by a search of its
    /// frequency, with its level and phase fitted) is taken out of each
    /// half second and what is left is measured against what was there.
    /// Returns the whole, the median half second and the worst one: a dropout
    /// spoils the whole and one half second, not the median.
    pub fn thd_n(samples: &[f32], rate: f64, near: f64) -> (f64, f64, f64) {
        let seg = (rate / 2.0) as usize;
        let (mut all_res, mut all_tot, mut worst) = (0f64, 0f64, f64::MIN);
        let mut each = Vec::new();
        for part in samples.chunks_exact(seg) {
            let mean = part.iter().map(|v| *v as f64).sum::<f64>() / seg as f64;
            let x: Vec<f64> = part.iter().map(|v| *v as f64 - mean).collect();
            let total: f64 = x.iter().map(|v| v * v).sum();
            let residual = |f: f64| {
                let w = 2.0 * std::f64::consts::PI * f / rate;
                let (mut cc, mut ss, mut cs, mut xc, mut xs) = (0f64, 0f64, 0f64, 0f64, 0f64);
                for (n, v) in x.iter().enumerate() {
                    let (s, c) = (w * n as f64).sin_cos();
                    cc += c * c;
                    ss += s * s;
                    cs += c * s;
                    xc += v * c;
                    xs += v * s;
                }
                let det = cc * ss - cs * cs;
                let (a, b) = ((xc * ss - xs * cs) / det, (xs * cc - xc * cs) / det);
                total - (a * xc + b * xs)
            };
            let (mut lo, mut hi) = (near - 8.0, near + 8.0);
            for _ in 0..40 {
                let (m1, m2) = (lo + (hi - lo) / 3.0, hi - (hi - lo) / 3.0);
                if residual(m1) < residual(m2) { hi = m2 } else { lo = m1 }
            }
            let res = residual((lo + hi) / 2.0).max(0.0);
            all_res += res;
            all_tot += total;
            each.push(10.0 * (res / total).log10());
            worst = worst.max(each[each.len() - 1]);
        }
        each.sort_by(f64::total_cmp);
        (10.0 * (all_res / all_tot).log10(), each[each.len() / 2], worst)
    }

    /// A tone sent by a sender `ppm` fast, played as the sound loop plays a
    /// network input; returns THD+N (whole, median and worst half second) of the left
    /// channel after `warm` s, over `seconds` s, with how many blocks were
    /// cut or silent. With `stalls` the loop stops for 150 ms every 7 s and then
    /// catches up with the blocks it owes, as a busy sound loop does. `LIVECRAFT_THD_WAV` names a file to keep the sound in.
    pub fn tone(
        ppm: i64,
        warm: u64,
        seconds: u64,
        stalls: bool,
    ) -> Result<(f64, f64, f64, usize, usize), String> {
        let port = free_udp_port()?;
        let sender = srt_tone_sender(port, ppm)?;
        sleep(Duration::from_secs(1));
        let url = format!("srt://127.0.0.1:{port}");
        let input = Input::new(1, "Réseau", Kind::Network { url, buffer_ms: 0 });
        let rt = sources::start(&input, 320, 180, 30, false);
        let ring = rt.audio.clone().ok_or("entrée réseau sans son")?;
        let mut drift = Drift::default();
        let (mut raw, mut out) = (vec![0f32; 2 * FRAMES + 2], vec![0f32; 2 * FRAMES]);
        let tick = Duration::from_millis(20);
        let (mut next, mut blocks, mut first) = (Instant::now(), 0u64, None::<u64>);
        let (mut heard, mut cuts, mut silences) = (Vec::<f32>::new(), 0, 0);
        let tracing = std::env::var_os("LIVECRAFT_THD_VERBOSE").is_some();
        let mut trace = std::collections::VecDeque::<String>::new();
        let mut last_p = 0f64;
        let hard_end = Instant::now() + Duration::from_secs(40 + warm + seconds);
        while Instant::now() < hard_end {
            if Instant::now() >= next {
                next += tick;
                let late = Instant::now().saturating_duration_since(next - tick).as_secs_f64();
                blocks += 1;
                if first.is_none() && ring.queued() > 0 {
                    first = Some(blocks);
                }
                if let Some(po) = rt.playout.as_ref().filter(|_| tracing) {
                    let mut po = po.lock().unwrap();
                    let behind = po.behind(playout::clock(), ring.left());
                    let line = format!(
                        "t {:.3} speed {:+.0} ppm behind {behind:?} queued {} pushed {} {}",
                        playout::clock(),
                        (drift.speed() - 1.0) * 1e6,
                        ring.queued(),
                        ring.pushed(),
                        po.trace(playout::clock())
                    );
                    if let Some(p) = po.position() {
                        if p - last_p > 0.05 && last_p > 0.0 {
                            println!("  JUMP {:.3} s: {line}", p - last_p);
                            println!("       before: {}", trace.back().map_or("", |s| s.as_str()));
                        }
                        last_p = p;
                    }
                    trace.push_back(line);
                    if trace.len() > 900 {
                        trace.pop_front();
                    }
                }
                let take = match &rt.playout {
                    Some(po) => timed_fill(po, &ring, &mut drift, late, &mut out),
                    None => {
                        let take = drift.take(ring.queued(), FRAMES, false);
                        fill(&ring, &take, &mut raw, &mut out);
                        take
                    }
                };
                if let Some(f) = first.filter(|f| blocks - f >= 50 * warm) {
                    cuts += usize::from(take.discard > 0);
                    silences += usize::from(take.silence > 0 || take.frames == 0);
                    if std::env::var_os("LIVECRAFT_THD_VERBOSE").is_some()
                        && (take.discard > 0 || take.silence > 0)
                    {
                        let l = rt.playout.as_ref().map_or(0.0, |p| p.lock().unwrap().latency());
                        trace
                            .iter()
                            .enumerate()
                            .filter(|(i, _)| i % 25 == 0 || i + 6 > trace.len())
                            .for_each(|(_, l)| println!("      {l}"));
                        println!(
                            "  block {} (t {:.2} s): {take:?}, L {l:.3} s, queued {}",
                            blocks - f - 50 * warm,
                            (blocks - f - 50 * warm) as f64 * 0.02,
                            ring.queued()
                        );
                    }
                    heard.extend(out.as_chunks::<2>().0.iter().map(|p| p[0]));
                    if blocks - f >= 50 * (warm + seconds) {
                        break;
                    }
                }
                if stalls && blocks % 350 == 0 {
                    sleep(Duration::from_millis(150));
                }
            }
            sleep(Duration::from_millis(2));
        }
        rt.shutdown();
        stop(sender);
        trace.iter().step_by(50).for_each(|l| println!("      {l}"));
        if heard.len() < 48_000 * seconds as usize / 2 {
            return Err(format!("trop peu de son entendu : {} échantillons", heard.len()));
        }
        if let Ok(path) = std::env::var("LIVECRAFT_THD_WAV") {
            let pcm: Vec<u8> = heard.iter().flat_map(|v| ((v * 32767.0) as i16).to_le_bytes()).collect();
            let mut wav = Vec::from(*b"RIFF");
            wav.extend((36 + pcm.len() as u32).to_le_bytes());
            wav.extend(*b"WAVEfmt ");
            wav.extend([16u32.to_le_bytes().as_slice(), &[1, 0, 1, 0], &48000u32.to_le_bytes()].concat());
            wav.extend([96000u32.to_le_bytes().as_slice(), &[2, 0, 16, 0]].concat());
            wav.extend(*b"data");
            wav.extend((pcm.len() as u32).to_le_bytes());
            wav.extend(pcm);
            std::fs::write(path, wav).map_err(|e| e.to_string())?;
        }
        let (whole, median, worst) = thd_n(&heard, 48_000.0, 1000.0);
        Ok((whole, median, worst, cuts, silences))
    }

    /// `cargo test network_sound_distortion -- --ignored --nocapture`: a
    /// network input's 1 kHz tone from a sender at 0 and +1000 ppm, two
    /// minutes each, and at +1000 ppm with the sound loop stalling now and
    /// then, must keep THD+N of the whole recording under -40 dB (a clean
    /// path gives about -58 dB), with no block cut or silent after the
    /// warm-up. The median half second is printed too.
    /// `LIVECRAFT_TIMING_WARM` and `LIVECRAFT_TIMING_SECONDS` set the warm-up
    /// and the measure.
    #[test]
    #[ignore = "measure: needs FFmpeg, runs for about seven minutes"]
    fn network_sound_distortion() {
        let (warm, run) = (seconds("LIVECRAFT_TIMING_WARM", 8), seconds("LIVECRAFT_TIMING_SECONDS", 120));
        let mut bad = Vec::new();
        let mut cases = vec![(0, false), (1000, false), (1000, true)];
        if let Some(only) = std::env::var("LIVECRAFT_THD_ONLY").ok().and_then(|v| v.parse().ok()) {
            cases = vec![(only, std::env::var_os("LIVECRAFT_THD_STALLS").is_some())];
        }
        for (ppm, stalls) in cases {
            let (whole, median, worst, cuts, silences) = tone(ppm, warm, run, stalls).unwrap();
            println!(
                "sender {ppm:+} ppm{}: THD+N {whole:.1} dB over all (median half second {median:.1}, worst {worst:.1}), cut blocks {cuts}, silent blocks {silences}",
                if stalls { ", loop stalling" } else { "" }
            );
            if whole > -40.0 || cuts > 0 || silences > 0 {
                bad.push(format!("{ppm} ppm, stalls {stalls}: {whole:.1} dB, {cuts} cut, {silences} silent"));
            }
        }
        assert!(bad.is_empty(), "{bad:?}");
    }

    /// A live input whose device or sender clock is `ppm` fast, a 1 kHz tone
    /// delivered to its ring in 10 ms lumps and played by the sound loop's
    /// path for such inputs (`Drift::take`), in simulated time: 60 s to
    /// settle, then 30 s measured. With `whole_frames` the speed is made as
    /// whole frames taken now and then and stretched over a block (`fill`,
    /// as it was); without, `play_timed`. Returns THD+N of the whole
    /// recording, in dB, and the blocks that cut or held sound.
    pub fn live_tone(ppm: f64, whole_frames: bool) -> (f64, usize) {
        use crate::sources::{AUDIO_RATE, Ring};
        let ring = Ring::new(2.5);
        let mut drift = Drift::default();
        let (mut raw, mut out) = (vec![0f32; 2 * FRAMES + 2], vec![0f32; 2 * FRAMES]);
        let (mut sent, mut made) = (0f64, 0usize);
        let (mut heard, mut dropouts) = (Vec::new(), 0);
        for block in 0..50 * 90 {
            for _ in 0..2 {
                // 10 ms of the device's time is 480 frames of its own.
                sent += AUDIO_RATE as f64 / 100.0 * (1.0 + ppm * 1e-6);
                let lump: Vec<f32> = (made..sent as usize)
                    .flat_map(|n| {
                        let v =
                            0.1 * (2.0 * std::f64::consts::PI * 1000.0 * n as f64 / AUDIO_RATE as f64).sin();
                        [v as f32; 2]
                    })
                    .collect();
                made = sent as usize;
                ring.push(&lump);
            }
            let take = drift.take(ring.queued(), FRAMES, false);
            if whole_frames {
                fill(&ring, &take, &mut raw, &mut out);
            } else {
                ring.discard(take.discard);
                drift.play_timed(&take, &mut out, &mut |b| ring.pull(b));
            }
            if block >= 50 * 60 {
                dropouts += usize::from(take.discard > 0 || take.silence > 0);
                heard.extend(out.as_chunks::<2>().0.iter().map(|p| p[0]));
            }
        }
        let (whole, _, _) = thd_n(&heard, AUDIO_RATE as f64, 1000.0);
        (whole, dropouts)
    }

    /// An input on a clock a little off (a microphone, NDI, a capture card)
    /// keeps its tone clean: the speed it needs is played as a speed, not as
    /// a frame short or long every so often.
    #[test]
    fn a_live_input_on_a_clock_a_little_off_plays_its_tone_cleanly() {
        for ppm in [-300.0, 300.0, 900.0] {
            let (before, _) = live_tone(ppm, true);
            let (after, dropouts) = live_tone(ppm, false);
            println!(
                "{ppm:+} ppm: THD+N {before:.1} dB with whole frames, {after:.1} dB now, {dropouts} cut or held"
            );
            assert!(after < -40.0, "{ppm} ppm: {after:.1} dB");
            assert_eq!(dropouts, 0, "{ppm} ppm");
        }
    }

    fn seconds(name: &str, default: u64) -> u64 {
        std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
    }

    /// `cargo test network_av_offset -- --ignored --nocapture`: a live SRT
    /// input with no buffer and a 1 s one. The beep and the flash start
    /// together at the sender; `LIVECRAFT_TIMING_WARM` and
    /// `LIVECRAFT_TIMING_SECONDS` set the warm-up and the measure.
    #[test]
    #[ignore = "measure: needs FFmpeg, runs for a minute or two"]
    fn network_av_offset() {
        let (warm, run) = (seconds("LIVECRAFT_TIMING_WARM", 6), seconds("LIVECRAFT_TIMING_SECONDS", 30));
        let mut failed = Vec::new();
        for buffer_ms in [0, 1000] {
            match measure(buffer_ms, warm, run) {
                Ok(m) => println!("{m:?}"),
                Err(e) => {
                    println!("buffer {buffer_ms}: {e}");
                    failed.push(e);
                }
            }
        }
        assert!(failed.is_empty(), "{failed:?}");
    }
}
