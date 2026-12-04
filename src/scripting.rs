//! Rhai scripts: a second script language next to the line format in `extras.rs`.
//! A Rhai script can read the desk (what is on air, what is recording) and decide,
//! which the line format cannot.

use crate::engine::Engine;
use crate::functions::Args;
use crate::model::{Script, ScriptLanguage};
use rhai::{Array, Dynamic, EvalAltResult, ImmutableString, Map, Position};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

type Fail = Box<EvalAltResult>;

/// A script gets a stack, a text and a list of these sizes at most: enough for a
/// show, small enough that a runaway loop fails with an error instead of eating
/// the memory the mixer needs.
const MAX_CALL_LEVELS: usize = 64;
const MAX_STRING_BYTES: usize = 1_000_000;
const MAX_ITEMS: usize = 10_000;
const MAX_EXPR_DEPTH: usize = 64;
const MAX_FN_EXPR_DEPTH: usize = 32;
/// Each container is bounded alone, but 10 000 arrays of 10 000 are gigabytes, and
/// Rhai checks a nested one only as it is built, not as it is filled in place. So
/// the work between two sleeps is bounded: every push costs at least one operation,
/// so this is also a ceiling on what a script can add to memory in one slice.
/// A script that waits (a show is mostly waiting) never meets it.
/// Two million is a few milliseconds of a bare loop, or about a second of
/// filling nested arrays, and far more than any show's work between two waits.
const MAX_OPS_PER_SLICE: u64 = 2_000_000;

/// How often `sleep` looks at the stop request.
const SLEEP_SLICE: Duration = Duration::from_millis(10);

/// The operations counted so far, and where the current slice of work began.
#[derive(Default)]
struct Work {
    now: AtomicU64,
    slice_start: AtomicU64,
}

/// What a script does to end quietly: a stop, not a failure.
fn terminated() -> Fail {
    EvalAltResult::ErrorTerminated(Dynamic::UNIT, Position::NONE).into()
}

fn failure(message: impl Into<String>) -> Fail {
    EvalAltResult::ErrorRuntime(Dynamic::from(message.into()), Position::NONE).into()
}

fn limited(engine: &mut rhai::Engine) {
    engine.set_max_call_levels(MAX_CALL_LEVELS);
    engine.set_max_string_size(MAX_STRING_BYTES);
    engine.set_max_array_size(MAX_ITEMS);
    engine.set_max_map_size(MAX_ITEMS);
    engine.set_max_expr_depths(MAX_EXPR_DEPTH, MAX_FN_EXPR_DEPTH);
}

/// "line 3, column 7: ..." for the editor, the window and the remote control.
fn describe(error: &rhai::ParseError) -> String {
    let at = error.1;
    match (at.line(), at.position()) {
        (Some(line), Some(column)) => t!("script.compile_at", line = line, column = column, error = error.0),
        (Some(line), None) => t!("script.compile_line", line = line, error = error.0),
        _ => error.0.to_string(),
    }
}

/// Whether a Rhai script compiles, without running anything. The editor asks on every
/// frame, so the answer is kept by the hash of the code (and the language of the
/// message): only a change to the text compiles again.
pub fn check(code: &str) -> Result<(), String> {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::hash::{Hash, Hasher};
    // More than a project has scripts; emptied when full so it can never grow.
    const KEPT: usize = 64;
    thread_local! {
        static ANSWERS: RefCell<HashMap<u64, Result<(), String>>> = RefCell::new(HashMap::new());
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    code.hash(&mut hasher);
    crate::i18n::language().code().hash(&mut hasher);
    let key = hasher.finish();
    if let Some(known) = ANSWERS.with(|a| a.borrow().get(&key).cloned()) {
        return known;
    }
    let answer = compile_check(code);
    ANSWERS.with(|a| {
        let mut a = a.borrow_mut();
        if a.len() >= KEPT {
            a.clear();
        }
        a.insert(key, answer.clone());
    });
    answer
}

/// A raw engine has no packages to register, so this costs next to nothing.
fn compile_check(code: &str) -> Result<(), String> {
    let mut engine = rhai::Engine::new_raw();
    limited(&mut engine);
    engine.compile(code).map(|_| ()).map_err(|e| describe(&e))
}

/// The text of an input given as a number or a name, or any other value a script passes.
fn text_of(v: &Dynamic, what: &str) -> Result<String, Fail> {
    if v.is_int() {
        return Ok(v.as_int().unwrap_or_default().to_string());
    }
    v.clone().into_string().map_err(|_| failure(t!("script.bad_argument", name = what)))
}

/// The keys of the map given to `api`, mapped onto what the desk's functions read.
fn args_from(map: &Map) -> Result<Args, Fail> {
    let mut a = Args::new();
    for (key, v) in map {
        match key.to_lowercase().as_str() {
            "input" => a.input = Some(text_of(v, "input")?),
            "value" => a.value = Some(text_of(v, "value")?),
            "selected_name" => a.selected_name = Some(text_of(v, "selected_name")?),
            "duration" => {
                a.duration = Some(
                    text_of(v, "duration")?.trim().parse().map_err(|_| failure(t!("script.bad_duration")))?,
                );
            }
            // A misspelt key silently ignored would be a show that does nothing.
            other => return Err(failure(t!("script.unknown_key", name = other))),
        }
    }
    Ok(a)
}

fn stopped(engine: &Engine, started_at: u64) -> bool {
    engine.script_stop.load(Ordering::Relaxed) != started_at || engine.quit.load(Ordering::Relaxed)
}

/// An engine with the desk's functions. A failed call becomes a script error and
/// ends the script, never an ignored line.
fn build(desk: &Arc<Engine>, started_at: u64) -> rhai::Engine {
    let mut rhai = rhai::Engine::new();
    limited(&mut rhai);

    // Checked at every operation, so a `loop {}` can be stopped too. A stop ends
    // the script with a unit; running out of work ends it with the reason.
    let work = Arc::new(Work::default());
    let (d, w) = (desk.clone(), work.clone());
    rhai.on_progress(move |ops| {
        if stopped(&d, started_at) {
            return Some(Dynamic::UNIT);
        }
        w.now.store(ops, Ordering::Relaxed);
        (ops.saturating_sub(w.slice_start.load(Ordering::Relaxed)) > MAX_OPS_PER_SLICE)
            .then(|| Dynamic::from(t!("script.too_much_work")))
    });

    let (d, w) = (desk.clone(), work);
    rhai.register_fn("sleep", move |ms: i64| -> Result<(), Fail> {
        // A real pause starts a new slice; `sleep(0)` in a loop would not be a pause.
        if ms > 0 {
            w.slice_start.store(w.now.load(Ordering::Relaxed), Ordering::Relaxed);
        }
        let end = Instant::now() + Duration::from_millis(ms.max(0) as u64);
        while Instant::now() < end {
            if stopped(&d, started_at) {
                return Err(terminated());
            }
            thread::sleep(SLEEP_SLICE.min(end.saturating_duration_since(Instant::now())));
        }
        Ok(())
    });

    let run = |desk: &Arc<Engine>, name: &str, a: Args| -> Result<(), Fail> {
        desk.call(name, &a).map_err(failure)
    };

    // Rhai reserves `call(...)` for function pointers, so the general action is `api`,
    // after the line format's `API.Function`.
    let d = desk.clone();
    rhai.register_fn("api", move |name: ImmutableString| run(&d, &name, Args::new()));
    let d = desk.clone();
    rhai.register_fn("api", move |name: ImmutableString, with: Map| run(&d, &name, args_from(&with)?));

    let d = desk.clone();
    rhai.register_fn("cut", move || run(&d, "Cut", Args::new()));
    let d = desk.clone();
    rhai.register_fn("cut", move |input: Dynamic| {
        run(&d, "CutDirect", Args::new().input(&text_of(&input, "input")?))
    });
    let d = desk.clone();
    rhai.register_fn("fade", move |ms: i64| {
        let mut a = Args::new();
        a.duration = Some(ms.clamp(0, u32::MAX as i64) as u32);
        run(&d, "Fade", a)
    });
    let d = desk.clone();
    rhai.register_fn("preview", move |input: Dynamic| {
        run(&d, "PreviewInput", Args::new().input(&text_of(&input, "input")?))
    });
    let d = desk.clone();
    rhai.register_fn("overlay_in", move |n: i64, input: Dynamic| {
        run(&d, &format!("OverlayInput{n}In"), Args::new().input(&text_of(&input, "input")?))
    });
    let d = desk.clone();
    rhai.register_fn("overlay_out", move |n: i64| run(&d, &format!("OverlayInput{n}Out"), Args::new()));
    // A title's two lines at once: `set_text("Lower third", "Guest Speaker", "Sunday Service")`.
    let d = desk.clone();
    rhai.register_fn("set_text", move |input: Dynamic, text: ImmutableString, sub: ImmutableString| {
        let input = text_of(&input, "input")?;
        let mut a = Args::new().input(&input);
        a.value = Some(text.to_string());
        run(&d, "SetText", a)?;
        let mut a = Args::new().input(&input);
        a.value = Some(sub.to_string());
        a.selected_name = Some("Subtitle".to_string());
        run(&d, "SetText", a)
    });
    let d = desk.clone();
    rhai.register_fn("set_text", move |input: Dynamic, text: ImmutableString| {
        let mut a = Args::new().input(&text_of(&input, "input")?);
        a.value = Some(text.to_string());
        run(&d, "SetText", a)
    });

    // Readers: copies taken under the lock, so a script never holds it.
    // Names are the ones shown on the cards, "" when nothing is there.
    let d = desk.clone();
    rhai.register_fn("program", move || -> ImmutableString {
        let s = d.state.lock().unwrap();
        name_of(&s, s.project.program)
    });
    let d = desk.clone();
    rhai.register_fn("preview", move || -> ImmutableString {
        let s = d.state.lock().unwrap();
        name_of(&s, s.project.preview)
    });
    let d = desk.clone();
    rhai.register_fn("overlay", move |n: i64| -> Result<ImmutableString, Fail> {
        let s = d.state.lock().unwrap();
        let slot =
            n.checked_sub(1).and_then(|i| usize::try_from(i).ok()).filter(|i| *i < s.project.overlays.len());
        let slot = slot.ok_or_else(|| failure(t!("functions.unknown_channel")))?;
        Ok(name_of(&s, s.project.overlays[slot]))
    });
    let d = desk.clone();
    rhai.register_fn("recording", move || d.is_recording());
    let d = desk.clone();
    rhai.register_fn("streaming", move || d.is_streaming());
    let d = desk.clone();
    rhai.register_fn("inputs", move || -> Array {
        let s = d.state.lock().unwrap();
        let one = |(n, i): (usize, &crate::model::Input)| {
            let mut m = Map::new();
            m.insert("number".into(), Dynamic::from((n + 1) as i64));
            m.insert("name".into(), Dynamic::from(i.name.clone()));
            m.insert("kind".into(), Dynamic::from(i.kind.api_type().to_string()));
            Dynamic::from_map(m)
        };
        s.project.inputs.iter().enumerate().map(one).collect()
    });
    rhai
}

fn name_of(s: &crate::engine::State, id: Option<u64>) -> ImmutableString {
    id.and_then(|id| s.input(id)).map(|i| i.name.as_str()).unwrap_or("").into()
}

impl Engine {
    /// Runs a script of either language on its own thread. A Rhai script that does
    /// not compile is refused here, so the caller sees the error with its line.
    pub fn start_script(self: &Arc<Self>, script: &Script) -> Result<(), String> {
        match script.language {
            ScriptLanguage::LineFormat => self.run_script(script.code.clone()),
            ScriptLanguage::Rhai => {
                self.start_rhai(script)?;
            }
        }
        Ok(())
    }

    pub(crate) fn start_rhai(self: &Arc<Self>, script: &Script) -> Result<JoinHandle<()>, String> {
        let started_at = self.script_stop.load(Ordering::Relaxed);
        let rhai = build(self, started_at);
        let ast = rhai.compile(&script.code).map_err(|e| format!("{}: {}", script.name, describe(&e)))?;
        let (desk, name) = (self.clone(), script.name.clone());
        Ok(thread::spawn(move || match rhai.run_ast(&ast) {
            Ok(()) => {}
            // A stop is what was asked for.
            Err(e) if matches!(&*e, EvalAltResult::ErrorTerminated(why, _) if why.is_unit()) => {}
            Err(e) if matches!(&*e, EvalAltResult::ErrorTerminated(..)) => {
                let EvalAltResult::ErrorTerminated(why, _) = *e else { unreachable!() };
                desk.report_script_error(format!("{name}: {why}"));
            }
            Err(e) => desk.report_script_error(format!("{name}: {e}")),
        }))
    }

    /// For the window's message line, and the log for whoever started the program from a terminal.
    pub fn report_script_error(&self, message: String) {
        eprintln!("{}", t!("script.failed", error = message));
        *self.script_error.lock().unwrap() = Some(message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Input, Kind, Project};

    fn desk() -> Arc<Engine> {
        let mut p = Project::blank();
        p.inputs = vec![
            Input::new(1, "Caméra", Kind::Bars),
            Input::new(2, "Plateau", Kind::Bars),
            Input::new(3, "Logo", Kind::Bars),
        ];
        // Cuts and fades are instant enough for a test to read the result.
        p.trans.iter_mut().for_each(|t| t.ms = 20);
        Engine::start(p)
    }

    fn rhai_script(code: &str) -> Script {
        Script { name: "essai".into(), code: code.into(), language: ScriptLanguage::Rhai }
    }

    fn finish(h: JoinHandle<()>) {
        let end = Instant::now() + Duration::from_secs(5);
        while !h.is_finished() && Instant::now() < end {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(h.is_finished(), "the script did not end");
        h.join().unwrap();
    }

    fn run(desk: &Arc<Engine>, code: &str) {
        finish(desk.start_rhai(&rhai_script(code)).unwrap());
    }

    fn program(desk: &Engine) -> Option<u64> {
        desk.state.lock().unwrap().project.program
    }

    fn error_of(desk: &Engine) -> String {
        desk.script_error.lock().unwrap().clone().unwrap_or_default()
    }

    #[test]
    fn a_project_saved_before_languages_loads_as_the_line_format_and_runs() {
        let old: Script = serde_json::from_str(r#"{"name":"vieux","code":"CutDirect Input=2"}"#).unwrap();
        assert_eq!(old.language, ScriptLanguage::LineFormat);
        let desk = desk();
        desk.start_script(&old).unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        while program(&desk) != Some(2) && Instant::now() < end {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(program(&desk), Some(2));
        desk.shutdown();
    }

    #[test]
    fn the_language_is_saved_and_read_back() {
        let json = serde_json::to_string(&rhai_script("cut()")).unwrap();
        let back: Script = serde_json::from_str(&json).unwrap();
        assert_eq!(back.language, ScriptLanguage::Rhai);
    }

    #[test]
    fn cut_and_api_change_the_program() {
        let desk = desk();
        run(&desk, r#"cut("Plateau")"#);
        assert_eq!(program(&desk), Some(2));
        run(&desk, "cut(3)");
        assert_eq!(program(&desk), Some(3));
        run(&desk, r#"api("CutDirect", #{ input: 1 })"#);
        assert_eq!(program(&desk), Some(1));
        run(&desk, r#"api("CutDirect", #{ input: "Plateau", duration: 100 })"#);
        assert_eq!(program(&desk), Some(2));
        desk.shutdown();
    }

    #[test]
    fn preview_and_fade_work_through_the_shortcuts() {
        let desk = desk();
        run(&desk, "preview(3); fade(20); sleep(200);");
        assert_eq!(program(&desk), Some(3));
        desk.shutdown();
    }

    #[test]
    fn overlays_go_in_and_out() {
        let desk = desk();
        run(&desk, r#"overlay_in(1, "Logo")"#);
        assert_eq!(desk.state.lock().unwrap().project.overlays[0], Some(3));
        run(&desk, "overlay_out(1)");
        assert_eq!(desk.state.lock().unwrap().project.overlays[0], None);
        desk.shutdown();
    }

    #[test]
    fn set_text_writes_either_line_of_a_title() {
        let mut p = Project::blank();
        p.inputs.push(Input::new(
            1,
            "Titre",
            Project::sample().inputs.into_iter().find(|i| matches!(i.kind, Kind::Title { .. })).unwrap().kind,
        ));
        let desk = Engine::start(p);
        run(&desk, r#"set_text("Titre", "Guest Speaker", "Sunday Service");"#);
        let lines = |desk: &Engine| {
            let s = desk.state.lock().unwrap();
            let Some(Kind::Title { text, sub, .. }) = s.input(1).map(|i| &i.kind) else { panic!() };
            (text.clone(), sub.clone())
        };
        assert_eq!(lines(&desk), ("Guest Speaker".into(), "Sunday Service".into()));
        // Two arguments change the first line only.
        run(&desk, r#"set_text(1, "Bonjour");"#);
        assert_eq!(lines(&desk), ("Bonjour".into(), "Sunday Service".into()));
        desk.shutdown();
    }

    #[test]
    fn the_readers_tell_what_is_on_air() {
        let desk = desk();
        run(&desk, r#"cut("Plateau"); preview(3); overlay_in(2, 1);"#);
        let check = r#"
            if program() != "Plateau" { throw "program " + program(); }
            if preview() != "Logo" { throw "preview " + preview(); }
            if overlay(2) != "Caméra" { throw "overlay 2 " + overlay(2); }
            if overlay(1) != "" { throw "overlay 1 " + overlay(1); }
            if recording() || streaming() { throw "outputs"; }
            let all = inputs();
            if all.len() != 3 || all[1].number != 2 || all[1].name != "Plateau" || all[1].kind != "Colour" {
                throw "inputs";
            }
        "#;
        run(&desk, check);
        assert_eq!(error_of(&desk), "");
        assert!(run_fails(&desk, "overlay(9)"));
        desk.shutdown();
    }

    fn run_fails(desk: &Arc<Engine>, code: &str) -> bool {
        *desk.script_error.lock().unwrap() = None;
        run(desk, code);
        desk.script_error.lock().unwrap().is_some()
    }

    #[test]
    fn a_script_can_branch_on_what_is_on_air() {
        let desk = desk();
        let code = r#"
            if program() == "Caméra" { cut("Plateau"); } else { cut("Caméra"); }
        "#;
        run(&desk, r#"cut("Caméra")"#);
        run(&desk, code);
        assert_eq!(program(&desk), Some(2));
        run(&desk, code);
        assert_eq!(program(&desk), Some(1));
        desk.shutdown();
    }

    #[test]
    fn a_compile_error_is_refused_with_its_line_and_column() {
        let desk = desk();
        let bad = rhai_script("let a = 1;\nlet b = ;\n");
        let e = desk.start_rhai(&bad).unwrap_err();
        // The test desk speaks French; the line and column numbers are what matter.
        assert!(e.contains("ligne 2, colonne 9"), "{e}");
        assert!(check("let b = ;").unwrap_err().contains("ligne 1, colonne 9"));
        assert!(check("let b = 1;").is_ok());
        // The remote control's ScriptStart sees the same refusal.
        desk.state.lock().unwrap().project.scripts.push(bad);
        let a = Args::new().value("essai");
        let e = desk.call("ScriptStart", &a).unwrap_err();
        assert!(e.contains("ligne 2"), "{e}");
        desk.shutdown();
    }

    #[test]
    fn a_failing_call_stops_the_script_and_is_reported() {
        let desk = desk();
        run(&desk, r#"cut("Personne"); cut("Plateau");"#);
        assert_eq!(program(&desk), None, "nothing after the failure ran");
        assert!(error_of(&desk).contains("essai"), "{}", error_of(&desk));
        assert!(run_fails(&desk, r#"api("PasUneFonction")"#));
        assert!(run_fails(&desk, r#"api("CutDirect", #{ inptu: 2 })"#), "a misspelt key");
        assert!(run_fails(&desk, "overlay_in(12, 1)"));
        desk.shutdown();
    }

    #[test]
    fn stop_all_ends_a_runaway_loop_and_a_long_sleep() {
        let desk = desk();
        // A loop with no pause at all ends by itself once its slice of work is
        // used, which takes milliseconds: these keep working with short pauses,
        // so only the stop can end them.
        let busy = "let i = 0; loop { i += 1; if i % 10000 == 0 { sleep(1); } }";
        let spinning = "while true { let x = 1; sleep(1); }";
        for code in [busy, "sleep(60000)", spinning] {
            let h = desk.start_rhai(&rhai_script(code)).unwrap();
            thread::sleep(Duration::from_millis(100));
            assert!(!h.is_finished(), "{code}");
            let began = Instant::now();
            desk.call("ScriptStopAll", &Args::new()).unwrap();
            finish(h);
            assert!(began.elapsed() < Duration::from_secs(2), "{code}");
        }
        assert_eq!(error_of(&desk), "", "a stop is not an error");
        desk.shutdown();
    }

    #[test]
    fn quitting_ends_a_runaway_loop_and_a_long_sleep() {
        let desk = desk();
        let a = desk.start_rhai(&rhai_script("loop { }")).unwrap();
        let b = desk.start_rhai(&rhai_script("sleep(60000)")).unwrap();
        thread::sleep(Duration::from_millis(100));
        desk.quit.store(true, Ordering::Relaxed);
        finish(a);
        finish(b);
        desk.shutdown();
    }

    #[test]
    fn the_limits_stop_a_runaway_string_array_and_recursion() {
        let desk = desk();
        for code in [
            r#"let s = "xxxxxxxx"; loop { s += s; }"#,
            "let a = []; loop { a.push(1); }",
            "fn f(n) { f(n + 1) } f(0)",
        ] {
            assert!(run_fails(&desk, code), "{code}");
        }
        desk.shutdown();
    }

    /// Each container is bounded, but nested ones are bounded only one at a time:
    /// 10 000 arrays of 10 000 would take gigabytes. The work a script may do
    /// between two sleeps is bounded instead.
    #[test]
    fn nested_containers_cannot_reach_gigabytes() {
        let desk = desk();
        let code = "let a = []; for i in 0..10000 { a.push([]); }                     for i in 0..10000 { for j in 0..10000 { a[i].push(j); } }";
        let began = Instant::now();
        assert!(run_fails(&desk, code));
        assert!(began.elapsed() < Duration::from_secs(5), "took {:?}", began.elapsed());
        assert!(error_of(&desk).contains("Trop de travail"), "{}", error_of(&desk));
        desk.shutdown();
    }

    #[test]
    fn a_long_show_with_pauses_is_not_cut_short() {
        let desk = desk();
        // Far more work in total than one slice allows, but paused between slices.
        let code = "for i in 0..20 { let a = []; for j in 0..5000 { a.push(j); } sleep(1); }";
        assert!(!run_fails(&desk, code), "{}", error_of(&desk));
        desk.shutdown();
    }

    #[test]
    fn the_editor_check_follows_the_code_it_kept() {
        let bad = "let z = ;";
        let first = check(bad).unwrap_err();
        assert_eq!(check(bad).unwrap_err(), first, "the same answer from the kept one");
        assert!(check("let z = 1;").is_ok());
        assert!(check(bad).is_err(), "the first answer is still right for the first text");
    }
}
