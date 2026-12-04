//! Interface tests: the real window and engine, driven by real clicks.

use super::*;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use std::thread::sleep;

/// Tests find widgets by their French text, whatever language this computer speaks.
fn saved(project: Project) -> Saved {
    Saved { language: "fr".into(), ..Saved::fresh(project) }
}

fn desk(project: Project) -> Harness<'static, App> {
    // Steps short enough for two clicks to count as a double click.
    let builder =
        Harness::builder().with_size(vec2(2200.0, 1100.0)).with_step_dt(0.05).with_accessibility_check(false);
    let mut h =
        builder.build_eframe(move |cc| App::assemble(cc, saved(project), None, "", None, None, false));
    h.run_steps(4);
    h
}

fn small_project() -> Project {
    let mut p = Project::sample();
    p.out_w = 320;
    p.out_h = 180;
    p.inputs.iter_mut().for_each(|i| i.compact = false);
    for t in &mut p.trans {
        t.ms = 60;
    }
    p.quick_play.ms = 60;
    p
}

fn click(h: &mut Harness<'static, App>, label: &str) {
    h.get_by_label(label).click();
    h.run_steps(3);
}

fn wait_ms(ms: u64) {
    sleep(Duration::from_millis(ms));
}

fn wait(h: &mut Harness<'static, App>, ms: u64) {
    sleep(Duration::from_millis(ms));
    h.run_steps(3);
}

/// Live threads take their time, more so with many tests running at once.
fn wait_for_air(h: &mut Harness<'static, App>, target: Option<u64>, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while h.state().with(|s| s.project.program != target || s.trans.is_some()) {
        assert!(Instant::now() < deadline, "{what} n'est pas arrivé au direct");
        wait(h, 20);
    }
}

fn project(h: &Harness<'static, App>) -> Project {
    h.state().with(|s| s.project.clone())
}

fn end(h: Harness<'static, App>) {
    h.state().engine.shutdown();
}

/// The reported bug: hide a channel, reshow it, the same input comes back.
#[test]
fn a_channel_brings_back_what_it_showed_not_the_preview() {
    let mut h = desk(small_project());
    click(&mut h, "Incrustation 1 Bandeau titre");
    assert_eq!(project(&h).overlays[0], Some(11));
    click(&mut h, "Entrée CAM 2");
    assert_eq!(project(&h).preview, Some(2));

    click(&mut h, "Canal 1");
    assert_eq!(project(&h).overlays[0], None);
    click(&mut h, "Canal 1");
    assert_eq!(project(&h).overlays[0], Some(11), "must not take the preview");
    click(&mut h, "Canal 1");
    click(&mut h, "Canal 1");
    assert_eq!(project(&h).overlays[0], Some(11), "still the same on a second round");
    end(h);
}

#[test]
fn an_unused_channel_takes_the_preview() {
    let mut h = desk(small_project());
    click(&mut h, "Entrée Horloge");
    click(&mut h, "Canal 5");
    assert_eq!(project(&h).overlays[4], Some(14));
    end(h);
}

#[test]
fn each_channel_keeps_its_own_memory() {
    let mut h = desk(small_project());
    click(&mut h, "Incrustation 2 Bandeau titre");
    click(&mut h, "Incrustation 3 Horloge");
    click(&mut h, "Canal 2");
    click(&mut h, "Canal 3");
    click(&mut h, "Canal 3");
    click(&mut h, "Canal 2");
    let p = project(&h);
    assert_eq!(p.overlays[1], Some(11));
    assert_eq!(p.overlays[2], Some(14));
    end(h);
}

#[test]
fn card_overlay_buttons_toggle_and_replace() {
    let mut h = desk(small_project());
    click(&mut h, "Incrustation 8 Bandeau titre");
    assert_eq!(project(&h).overlays[7], Some(11));
    click(&mut h, "Incrustation 8 Horloge");
    assert_eq!(project(&h).overlays[7], Some(14));
    click(&mut h, "Incrustation 8 Horloge");
    assert_eq!(project(&h).overlays[7], None);
    click(&mut h, "Canal 8");
    assert_eq!(project(&h).overlays[7], Some(14), "the one shown last");
    end(h);
}

#[test]
fn a_closed_input_does_not_come_back_on_a_channel() {
    let mut h = desk(small_project());
    click(&mut h, "Incrustation 1 Horloge");
    click(&mut h, "Canal 1");
    click(&mut h, "Fermer Horloge");
    click(&mut h, "Entrée CAM 2");
    click(&mut h, "Canal 1");
    assert_eq!(project(&h).overlays[0], Some(2));
    end(h);
}

#[test]
fn clicking_a_card_previews_and_cut_swaps() {
    let mut h = desk(small_project());
    click(&mut h, "Entrée CAM 3");
    assert_eq!(project(&h).preview, Some(3));
    let before = project(&h).program;
    click(&mut h, "Coupe");
    let p = project(&h);
    assert_eq!(p.program, Some(3));
    assert_eq!(p.preview, before);
    end(h);
}

#[test]
fn quick_play_and_every_transition_button_reach_air() {
    let mut h = desk(small_project());
    for button in ["Passer au direct", "Fondu", "Fusion", "Rideau", "Zoom"] {
        let target = project(&h).preview;
        click(&mut h, button);
        wait_for_air(&mut h, target, button);
    }
    end(h);
}

#[test]
fn card_go_and_card_cut_work_on_their_own_input() {
    let mut h = desk(small_project());
    click(&mut h, "GO CAM 3");
    wait_for_air(&mut h, Some(3), "GO");
    click(&mut h, "Coupe CAM 2");
    assert_eq!(project(&h).program, Some(2));
    end(h);
}

#[test]
fn fade_to_black_turns_on_and_off() {
    let mut h = desk(small_project());
    click(&mut h, "Fondu au noir");
    assert!(h.state().with(|s| s.ftb));
    click(&mut h, "Fondu au noir");
    assert!(!h.state().with(|s| s.ftb));
    end(h);
}

#[test]
fn a_production_clock_can_show_the_show_and_its_buttons_start_pause_and_reset_it() {
    let mut h = desk(small_project());
    h.state_mut().with(|s| s.project.clocks[0].precision = 0);
    h.state_mut().clocks_open = true;
    h.run_steps(3);
    h.get_all_by_label("Émission").next().unwrap().click();
    h.run_steps(3);
    assert_eq!(project(&h).clocks[0].kind, ClockType::Show);
    assert_eq!(project(&h).clocks[0].precision, 1, "minutes would look frozen, so it moves to seconds");
    assert!(!h.state().with(|s| s.clock.running()));
    click(&mut h, "Émission Démarrer");
    assert!(h.state().with(|s| s.clock.running()), "start runs it");
    wait(&mut h, 1100);
    let seen = h.state().with(|s| s.clock.elapsed(Instant::now()));
    assert!(seen >= Duration::from_secs(1), "it counts: {seen:?}");
    click(&mut h, "Émission Pause");
    assert!(!h.state().with(|s| s.clock.running()), "pause stops it");
    click(&mut h, "Émission Démarrer");
    assert!(h.state().with(|s| s.clock.running()), "and it resumes");
    click(&mut h, "Émission Remettre à zéro");
    let (running, spent) = h.state().with(|s| (s.clock.running(), s.clock.elapsed(Instant::now())));
    assert!(!running && spent == Duration::ZERO, "reset stops it at zero");
    end(h);
}

#[test]
fn loading_a_project_does_not_reset_a_running_show_clock() {
    let h = desk(small_project());
    let engine = h.state().engine.clone();
    engine.call("StartShowClock", &Args::new()).unwrap();
    wait_ms(1100);
    let before = engine.state.lock().unwrap().clock.elapsed(Instant::now());
    engine.load_project(Project::blank());
    let s = engine.state.lock().unwrap();
    assert!(s.clock.running(), "still running");
    assert!(s.clock.elapsed(Instant::now()) >= before, "and not back at zero");
    drop(s);
    end(h);
}

#[test]
fn tabs_filter_and_search_narrow_the_cards() {
    let mut h = desk(small_project());
    click(&mut h, "TEXTES");
    assert!(h.query_by_label("Entrée CAM 1").is_none());
    assert!(h.query_by_label("Entrée Bandeau titre").is_some());
    click(&mut h, "Tout");
    assert!(h.query_by_label("Entrée CAM 1").is_some());
    h.state_mut().search = "horl".into();
    h.run_steps(3);
    assert!(h.query_by_label("Entrée CAM 1").is_none());
    assert!(h.query_by_label("Entrée Horloge").is_some());
    end(h);
}

#[test]
fn closing_then_undo_restores_the_input_and_its_place_in_scenes() {
    let mut h = desk(small_project());
    let count = project(&h).inputs.len();
    click(&mut h, "Fermer CAM 1");
    assert_eq!(project(&h).inputs.len(), count - 1);
    click(&mut h, "Annuler");
    let p = project(&h);
    assert_eq!(p.inputs.len(), count);
    assert_eq!(p.inputs[0].name, "CAM 1");
    let scene = p.inputs.iter().find(|i| i.name == "2 CAM").unwrap();
    assert!(scene.layers.iter().any(|l| l.input == 1), "the layer comes back too");
    end(h);
}

#[test]
fn the_padlock_protects_inputs() {
    let mut h = desk(small_project());
    click(&mut h, "Cadenas");
    let count = project(&h).inputs.len();
    click(&mut h, "Fermer CAM 1");
    assert_eq!(project(&h).inputs.len(), count);
    click(&mut h, "Cadenas");
    click(&mut h, "Fermer CAM 1");
    assert_eq!(project(&h).inputs.len(), count - 1);
    end(h);
}

#[test]
fn simple_mode_hides_card_buttons_and_returns() {
    let mut h = desk(small_project());
    click(&mut h, "Simple");
    assert!(h.query_by_label("GO CAM 1").is_none());
    click(&mut h, "Avancé");
    assert!(h.query_by_label("GO CAM 1").is_some());
    end(h);
}

#[test]
fn audio_strip_buttons_change_only_sound() {
    let mut h = desk(small_project());
    let version = h.state().with(|s| s.version);
    click(&mut h, "Muet Son de test");
    let tone = |p: &Project| p.inputs.iter().find(|i| i.name == "Son de test").unwrap().audio.clone();
    assert!(!tone(&project(&h)).muted);
    click(&mut h, "Bus A Son de test");
    assert_eq!(tone(&project(&h)).buses & 2, 2);
    click(&mut h, "Suivi Son de test");
    assert!(tone(&project(&h)).follow);
    click(&mut h, "Solo Son de test");
    assert!(h.state().with(|s| !s.solo.is_empty()));
    assert_eq!(h.state().with(|s| s.version), version, "the picture has nothing to redo");
    end(h);
}

#[test]
fn new_project_asks_first_and_can_be_cancelled() {
    let mut h = desk(small_project());
    let count = project(&h).inputs.len();
    click(&mut h, "Nouveau");
    click(&mut h, "Annuler");
    assert_eq!(project(&h).inputs.len(), count);
    click(&mut h, "Nouveau");
    click(&mut h, "Tout vider");
    assert!(project(&h).inputs.is_empty());
    end(h);
}

#[test]
fn every_tab_of_input_settings_opens_for_every_kind_of_input() {
    let mut p = small_project();
    let extra = [
        Kind::Image { path: "x.png".into() },
        Kind::Video { path: "x.mp4".into(), looped: true, mark_in: 0, mark_out: 0, rate: 1.0 },
        Kind::AudioFile { path: "x.mp3".into(), looped: false },
        Kind::List { items: Vec::new(), auto_next: true, auto_first: false, looped: false, shuffle: false },
        Kind::Photos { folder: "x".into(), seconds: 0.0 },
        Kind::ImageSequence { first: "x0001.png".into(), fps: 30.0, looped: true },
        Kind::Dvd { path: "C:/introuvable/disque.iso".into(), title: 1 },
        Kind::PowerPoint { path: "x.pptx".into() },
        Kind::Camera { device: "x".into(), ptz_host: String::new(), mode: String::new() },
        Kind::Network { url: "srt://127.0.0.1:1".into(), buffer_ms: 0 },
        Kind::Ndi { source: String::new() },
        Kind::Omt { source: "omt://127.0.0.1:1".into() },
        Kind::Browser { url: "about:blank".into(), alpha: false },
        Kind::Microphone { device: "x".into() },
        Kind::Designed { objects: Vec::new(), anim_ms: 500 },
        Kind::Mix { preview: Some(1), output: Some(2), ms: 500 },
        Kind::Telestrator { background: None },
        crate::sets::new_set(SetLook::Evening),
        Kind::Replay,
        crate::call::new_call(),
    ];
    for (n, kind) in extra.into_iter().enumerate() {
        p.inputs.push(Input::new(100 + n as u64, format!("Essai {n}"), kind));
    }
    let ids: Vec<u64> = p.inputs.iter().map(|i| i.id).collect();
    let mut h = desk(p);
    for id in ids {
        h.state_mut().editing = Some(id);
        for tab in 0..10 {
            h.state_mut().edit_tab = tab;
            h.run_steps(2);
        }
    }
    end(h);
}

/// An input added from the menu used to have its settings closed again at
/// once, as the window read the project from before the click.
#[test]
fn a_web_page_added_from_the_menu_opens_its_settings() {
    let mut h = desk(small_project());
    click(&mut h, "Ajouter une entrée");
    click(&mut h, "Page web");
    let added = project(&h).inputs.iter().find(|i| matches!(i.kind, Kind::Browser { .. })).map(|i| i.id);
    assert!(added.is_some());
    assert_eq!(h.state().editing, added);
    assert!(h.query_by_label("Adresse de la page").is_some(), "its address can be typed at once");
    end(h);
}

fn calls(h: &Harness<'static, App>) -> Vec<(u64, String)> {
    let p = project(h);
    p.inputs
        .iter()
        .filter_map(|i| match &i.kind {
            Kind::VideoCall { token, .. } => Some((i.id, token.clone())),
            _ => None,
        })
        .collect()
}

/// The link shown is the one the desk answers, a new one shuts the old one
/// out, and two guests never share a link.
#[test]
fn a_video_call_shows_the_link_that_lets_its_guest_in() {
    let mut h = desk(small_project());
    click(&mut h, "Ajouter une entrée");
    click(&mut h, "Appel vidéo");
    let found = calls(&h);
    assert_eq!(found.len(), 1);
    let (id, first) = found[0].clone();
    assert_eq!(h.state().editing, Some(id), "its settings open at once, link in view");
    let link = |token: &str| format!("https://127.0.0.1:{}/call/{token}", crate::api::HTTP_PORT);
    assert!(h.query_by_label(&link(&first)).is_some(), "shown: {:?}", link(&first));
    assert!(h.state().engine.guest_page(&first).is_some(), "the link shown opens the guest's page");

    click(&mut h, "Nouveau lien");
    let renewed = calls(&h)[0].1.clone();
    assert_ne!(renewed, first);
    assert!(h.query_by_label(&link(&first)).is_none(), "the old link is no longer shown");
    assert!(h.query_by_label(&link(&renewed)).is_some());
    assert!(h.state().engine.guest_page(&first).is_none(), "the old link no longer opens anything");
    assert!(h.state().engine.guest_page(&renewed).is_some());

    click(&mut h, "Ajouter une entrée");
    click(&mut h, "Appel vidéo");
    let both = calls(&h);
    assert_eq!(both.len(), 2);
    assert_ne!(both[0].1, both[1].1, "each guest has a link of their own");
    end(h);
}

/// A copy of a call is a call of its own: one link for both would let the
/// copy's holder into the original's call.
#[test]
fn a_duplicated_call_gets_a_link_of_its_own() {
    let mut h = desk(small_project());
    click(&mut h, "Ajouter une entrée");
    click(&mut h, "Appel vidéo");
    // What the card's "Dupliquer" does; the card itself may be scrolled away.
    let call = project(&h).inputs.iter().find(|i| matches!(i.kind, Kind::VideoCall { .. })).cloned().unwrap();
    h.state_mut().duplicate_input(&call);
    h.run_steps(3);
    let found = calls(&h);
    assert_eq!(found.len(), 2, "{found:?}");
    assert_ne!(found[0].1, found[1].1, "the copy has a link of its own");
    for (_, token) in &found {
        assert!(h.state().engine.guest_page(token).is_some(), "each link opens its own call");
    }
    end(h);
}

/// In English, a video call's settings say nothing in French, and the way to
/// the network setting is named as that window names it.
#[test]
fn a_video_call_is_set_up_in_english_too() {
    use crate::i18n::{Lang, set_language};
    // Before the desk, so the demo inputs are named in English; after it, as
    // the window starts in the language saved with it.
    set_language(Lang::En);
    let mut h = desk(small_project());
    set_language(Lang::En);
    h.run_steps(2);
    click(&mut h, "Add input");
    click(&mut h, "Video call");
    for shown in
        ["Link to send the guest", "Copy link", "New link", "Waiting for the guest", "Address in the link"]
    {
        assert!(h.query_by_label(shown).is_some(), "{shown}");
    }
    let way = "Only this computer can open this link. For a guest elsewhere, tick “Reachable from the local network” \
               in Settings, Web control, then restart.";
    assert!(h.query_by_label(way).is_some(), "{way}");
    assert_eq!(french_left(&h), Vec::<String>::new(), "French left on screen");
    end(h);
}

#[test]
fn every_settings_tab_and_tool_window_opens() {
    let mut h = desk(small_project());
    h.state_mut().settings_open = true;
    for tab in 0..11 {
        h.state_mut().settings_tab = tab;
        h.run_steps(2);
    }
    h.state_mut().settings_open = false;
    let s = h.state_mut();
    s.playlist_open = true;
    s.overlays_open = true;
    s.categories_open = true;
    s.clocks_open = true;
    s.stats_open = true;
    s.help_open = true;
    s.multi_open = true;
    s.replay_open = true;
    s.scope_open = true;
    h.run_steps(4);
    for pick in 0..16 {
        h.state_mut().overlay_pick = pick;
        h.run_steps(2);
    }
    end(h);
}

/// The settings say what composes the picture, and unticking the card really
/// moves the work to the processor without the output stopping.
#[test]
fn the_settings_show_and_switch_what_composes_the_picture() {
    let mut h = desk(small_project());
    h.state_mut().settings_open = true;
    h.state_mut().settings_tab = 0;
    let engine = h.state().engine.clone();
    let deadline = Instant::now() + Duration::from_secs(10);
    while *engine.compositor.lock().unwrap() == Compositor::Starting {
        assert!(Instant::now() < deadline, "the mixer never chose");
        wait(&mut h, 20);
    }
    h.run_steps(2);
    assert!(
        h.query_by_label_contains("Sur la carte graphique").is_some()
            || h.query_by_label_contains("Sur le processeur").is_some()
    );

    click(&mut h, "Composer sur la carte graphique");
    assert!(!engine.use_gpu.load(Ordering::Relaxed));
    let deadline = Instant::now() + Duration::from_secs(5);
    while *engine.compositor.lock().unwrap() != Compositor::Cpu("choisi dans les réglages".into()) {
        assert!(Instant::now() < deadline, "still {:?}", engine.compositor.lock().unwrap());
        wait(&mut h, 20);
    }
    h.run_steps(2);
    assert!(h.query_by_label_contains("Sur le processeur : choisi dans les réglages").is_some());
    assert!(h.query_by_label_contains("seule la carte graphique les fait plus petites").is_some());
    let seq = engine.program_seq.load(Ordering::Acquire);
    click(&mut h, "Coupe");
    let deadline = Instant::now() + Duration::from_secs(5);
    while engine.program_seq.load(Ordering::Acquire) == seq {
        assert!(Instant::now() < deadline, "no output after the switch");
        wait(&mut h, 20);
    }

    click(&mut h, "Composer sur la carte graphique");
    let deadline = Instant::now() + Duration::from_secs(5);
    while *engine.compositor.lock().unwrap() == Compositor::Cpu("choisi dans les réglages".into()) {
        assert!(Instant::now() < deadline, "ticking it again changes nothing");
        wait(&mut h, 20);
    }
    // The card again, or why not.
    let deadline = Instant::now() + Duration::from_secs(10);
    while *engine.compositor.lock().unwrap() == Compositor::Starting {
        assert!(Instant::now() < deadline, "the card never opened again");
        wait(&mut h, 20);
    }
    end(h);
}

/// Each script picks its own language in the settings, and a Rhai script that
/// does not compile says where, under its editor.
#[test]
fn a_script_is_switched_to_rhai_in_the_settings_and_shows_its_error() {
    use crate::model::{Script, ScriptLanguage};
    let mut p = small_project();
    let lines = |name: &str, code: &str| Script {
        name: name.into(),
        code: code.into(),
        language: ScriptLanguage::LineFormat,
    };
    p.scripts = vec![lines("Premier", "let b = ;"), lines("Second", "Cut")];
    let mut h = desk(p);
    h.state_mut().settings_open = true;
    h.state_mut().settings_tab = settings::TAB_SCRIPTS;
    h.run_steps(3);
    assert_eq!(
        h.query_all_by_label_contains("colonne 9").count(),
        0,
        "the line format is not checked as Rhai"
    );
    h.get_all_by_role(egui::accesskit::Role::ComboBox).next().unwrap().click();
    h.run_steps(3);
    click(&mut h, "Rhai");
    let scripts = project(&h).scripts;
    assert_eq!(scripts[0].language, ScriptLanguage::Rhai);
    assert_eq!(scripts[1].language, ScriptLanguage::LineFormat, "each script has its own choice");
    assert_eq!(
        h.query_all_by_label_contains("ligne 1, colonne 9").count(),
        1,
        "the error shows under the editor"
    );
    end(h);
}

/// A recording profile for editing is chosen from the recording settings,
/// and hides the bitrate and container it sets itself.
#[test]
fn a_recording_profile_for_editing_is_chosen_in_the_settings() {
    let mut h = desk(small_project());
    h.state_mut().settings_open = true;
    h.state_mut().settings_tab = 3;
    h.run_steps(3);
    let bitrates = h.query_all_by_label_contains("Vidéo (kb/s)").count();
    assert!(bitrates > 0);
    let containers = h.query_all_by_label("mkv").count();
    assert!(containers > 0);
    h.get_all_by_role(egui::accesskit::Role::ComboBox).next().unwrap().click();
    h.run_steps(3);
    click(&mut h, "AVI MagicYUV (sans perte)");
    assert_eq!(project(&h).records[0].profile, "magicyuv");
    assert_eq!(project(&h).records[0].extension(), "avi");
    assert_eq!(h.query_all_by_label_contains("Pour le montage").count(), 1);
    assert_eq!(
        h.query_all_by_label_contains("Vidéo (kb/s)").count(),
        bitrates / 2,
        "only the other recorder has a bitrate"
    );
    assert_eq!(h.query_all_by_label("mkv").count(), containers / 2, "no container choice either");
    // Back to the standard choice brings them all back.
    h.get_all_by_role(egui::accesskit::Role::ComboBox).next().unwrap().click();
    h.run_steps(3);
    h.get_all_by_label("Standard (conteneur et codec au choix)").last().unwrap().click();
    h.run_steps(3);
    assert_eq!(project(&h).records[0].profile, "");
    assert_eq!(h.query_all_by_label_contains("Vidéo (kb/s)").count(), bitrates);
    assert_eq!(h.query_all_by_label("mkv").count(), containers);
    end(h);
}

/// The recorder's codec list starts with "Automatic", which is kept in the
/// project when chosen, and a saved codec is left as it was.
#[test]
fn the_automatic_codec_is_offered_and_saved() {
    let mut p = small_project();
    p.records[0].codec = "libx264".into();
    p.records[1].codec = "libx264".into();
    let mut h = desk(p);
    h.state_mut().settings_open = true;
    h.state_mut().settings_tab = 3;
    h.run_steps(3);
    assert_eq!(h.query_all_by_label_contains("Automatique").count(), 0, "a saved libx264 is not changed");
    // Each recorder has its profile list, then its codec list.
    h.get_all_by_role(egui::accesskit::Role::ComboBox).nth(1).unwrap().click();
    h.run_steps(3);
    let entry = h.get_all_by_label_contains("Automatique").next().expect("an Automatic entry");
    assert!(
        egui_kittest::kittest::NodeT::accesskit_node(&entry)
            .label()
            .is_some_and(|l| l.starts_with("Automatique (") && !l.contains("))")),
        "its label says what it comes to, or that it is being checked"
    );
    entry.click();
    h.run_steps(3);
    assert_eq!(project(&h).records[0].codec, "auto");
    assert_eq!(project(&h).records[1].codec, "libx264", "the other recorder is left alone");
    let saved = serde_json::to_string(&project(&h)).unwrap();
    let reopened: Project = serde_json::from_str(&saved).unwrap();
    assert_eq!(reopened.records[0].codec, "auto");
    end(h);
}

/// Each recorder and stream destination picks its own size and rate, within
/// the project's: its height at the project's shape, and the project's rate
/// or a division of it.
#[test]
fn an_output_picks_its_own_size_and_rate_in_the_settings() {
    let mut p = small_project();
    // Sizes are offered up to the project's height, never above.
    (p.out_w, p.out_h) = (1280, 720);
    let mut h = desk(p);
    h.state_mut().settings_open = true;
    h.state_mut().settings_tab = 3;
    h.run_steps(3);
    assert_eq!(project(&h).records[0].size, "");
    // The first recorder's combo boxes: profile, encoder, size, rate.
    h.get_all_by_role(egui::accesskit::Role::ComboBox).nth(2).unwrap().click();
    h.run_steps(3);
    assert_eq!(h.query_all_by_label("540p (960x540)").count(), 1);
    assert_eq!(h.query_all_by_label("1080p (1920x1080)").count(), 0, "no upscaling offered");
    click(&mut h, "360p (640x360)");
    assert_eq!(project(&h).records[0].size, "360p");
    // The project is at 30 pictures a second: half and a third are offered.
    h.get_all_by_role(egui::accesskit::Role::ComboBox).nth(3).unwrap().click();
    h.run_steps(3);
    assert_eq!(h.query_all_by_label("1/3 de la cadence du projet (10 i/s)").count(), 1);
    click(&mut h, "1/2 de la cadence du projet (15 i/s)");
    assert_eq!(project(&h).records[0].rate_div, 2);
    // The other recorder is left as it was.
    assert_eq!((project(&h).records[1].size.as_str(), project(&h).records[1].rate_div), ("", 1));
    end(h);
}

/// A recording can be set by quality: choosing it shows the slider in place of
/// the bitrate and saves the mode. An editing profile has no such choice.
#[test]
fn a_recording_is_set_by_quality_from_the_settings() {
    let mut p = small_project();
    p.records[0].codec = "libx264".into();
    p.records[1].codec = "libx264".into();
    let mut h = desk(p);
    h.state_mut().settings_open = true;
    h.state_mut().settings_tab = 3;
    h.run_steps(3);
    assert_eq!(h.query_all_by_label_contains("Qualité (0 à 100)").count(), 0);
    let bitrates = h.query_all_by_label_contains("Vidéo (kb/s)").count();
    assert!(bitrates > 0);
    // The first "Qualité" button belongs to recorder 1.
    h.get_all_by_label("Qualité").next().unwrap().click();
    h.run_steps(3);
    assert_eq!(project(&h).records[0].rate_mode, RateMode::Quality);
    assert_eq!(project(&h).records[1].rate_mode, RateMode::Bitrate, "the other recorder is left alone");
    assert!(h.query_all_by_label_contains("Qualité (0 à 100)").count() > 0, "the slider shows");
    assert_eq!(
        h.query_all_by_label_contains("Vidéo (kb/s)").count(),
        bitrates / 2,
        "in place of the bitrate"
    );
    // An editing profile sets its own rate: no choice, and nothing to act on.
    h.get_all_by_role(egui::accesskit::Role::ComboBox).next().unwrap().click();
    h.run_steps(3);
    click(&mut h, "AVI MagicYUV (sans perte)");
    assert_eq!(h.query_all_by_label_contains("Qualité (0 à 100)").count(), 0);
    assert_eq!(project(&h).records[0].quality(), None);
    end(h);
}

/// The same pickers on the streaming tab: a destination of its own quality
/// has them, and what it picks is its own.
#[test]
fn a_stream_destination_picks_its_own_size_and_rate() {
    let mut p = small_project();
    (p.out_w, p.out_h) = (1280, 720);
    p.streams[1].shared = false;
    let mut h = desk(p);
    h.state_mut().settings_open = true;
    h.state_mut().settings_tab = 4;
    h.run_steps(3);
    // Destination 1: codec, size, rate; then destination 2: codec, size, rate.
    let boxes = h.get_all_by_role(egui::accesskit::Role::ComboBox).count();
    assert!(boxes >= 6, "{boxes} combo boxes");
    h.get_all_by_role(egui::accesskit::Role::ComboBox).nth(4).unwrap().click();
    h.run_steps(3);
    click(&mut h, "360p (640x360)");
    assert_eq!(project(&h).streams[1].size, "360p");
    h.get_all_by_role(egui::accesskit::Role::ComboBox).nth(5).unwrap().click();
    h.run_steps(3);
    click(&mut h, "1/3 de la cadence du projet (10 i/s)");
    assert_eq!(project(&h).streams[1].rate_div, 3);
    assert_eq!((project(&h).streams[0].size.as_str(), project(&h).streams[0].rate_div), ("", 1));
    end(h);
}

/// The compact row of an SRT output shows the numbers only, and picks the
/// same as the others.
#[test]
fn an_srt_output_picks_its_own_size_and_rate() {
    let mut p = small_project();
    (p.out_w, p.out_h) = (1280, 720);
    let mut h = desk(p);
    h.state_mut().settings_open = true;
    h.state_mut().settings_tab = 2;
    h.run_steps(3);
    // Four rows, each with a size and a rate (named when hovered, the words
    // the interface speaks), the rate in the translated unit.
    assert_eq!(h.query_all_by_label("Taille").count(), 4);
    assert_eq!(h.query_all_by_label("Cadence").count(), 4);
    let shown = |h: &Harness<'static, App>, name: &str| -> Vec<String> {
        h.get_all_by_label(name)
            .map(|n| egui_kittest::kittest::NodeT::accesskit_node(&n).value().unwrap_or_default().to_string())
            .collect()
    };
    assert_eq!(shown(&h, "Taille"), ["1280x720"; 4]);
    assert_eq!(shown(&h, "Cadence"), ["30 i/s"; 4], "the translated unit, not a fixed English one");
    h.get_all_by_label("Taille").next().unwrap().click();
    h.run_steps(3);
    click(&mut h, "540p (960x540)");
    assert_eq!(project(&h).srt[0].size, "540p");
    h.get_all_by_label("Cadence").next().unwrap().click();
    h.run_steps(3);
    click(&mut h, "1/2 de la cadence du projet (15 i/s)");
    assert_eq!(project(&h).srt[0].rate_div, 2);
    assert_eq!(shown(&h, "Cadence")[..2], ["15 i/s", "30 i/s"]);
    assert_eq!((project(&h).srt[1].size.as_str(), project(&h).srt[1].rate_div), ("", 1));
    end(h);
}

#[test]
fn a_settings_change_does_not_undo_what_the_desk_just_did() {
    let mut h = desk(small_project());
    click(&mut h, "Entrée CAM 3");
    h.state_mut().settings_open = true;
    h.state_mut().settings_tab = 1;
    h.run_steps(3);
    // A cut landing in the same frame as an edit must survive it.
    let program = project(&h).program;
    click(&mut h, "Coupe");
    assert_ne!(project(&h).program, program);
    let air = project(&h).program;
    h.run_steps(3);
    assert_eq!(project(&h).program, air);
    end(h);
}

#[test]
fn an_empty_desk_shows_its_hint_and_buttons_are_safe() {
    let mut h = desk(Project::blank());
    for button in ["Passer au direct", "Coupe", "Fondu", "Canal 1", "Fondu au noir"] {
        click(&mut h, button);
    }
    wait(&mut h, 200);
    click(&mut h, "Fondu au noir");
    assert!(project(&h).inputs.is_empty());
    end(h);
}

#[test]
fn an_ndi_or_omt_input_comes_from_the_menu_and_asks_for_its_source() {
    let mut h = desk(small_project());
    let before = project(&h).inputs.len();
    click(&mut h, "Ajouter une entrée");
    click(&mut h, "OMT");
    click(&mut h, "Autre source OMT…");
    let p = project(&h);
    assert_eq!(p.inputs.len(), before + 1);
    let added = p.inputs.last().unwrap().clone();
    assert_eq!(added.kind, Kind::Omt { source: String::new() });
    assert_eq!(h.state().editing, Some(added.id), "ses réglages s'ouvrent pour choisir la source");
    h.get_by_label("Nom exact");
    let rt = h.state().engine.rt(added.id).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !rt.status().is_some_and(|s| s.contains("Choisissez une source OMT")) {
        assert!(Instant::now() < deadline, "la carte doit dire quoi faire : {:?}", rt.status());
        wait(&mut h, 20);
    }
    end(h);
}

#[test]
fn network_outputs_start_and_stop_from_the_settings() {
    let mut h = desk(project_with_unique_net_names());
    h.state_mut().settings_open = true;
    h.state_mut().settings_tab = 2;
    h.run_steps(3);
    let engine = h.state().engine.clone();
    click(&mut h, "Démarrer NDI / OMT");
    assert!(!engine.is_net());
    let said =
        |h: &Harness<'static, App>| h.state().message.as_ref().map(|(m, _)| m.clone()).unwrap_or_default();
    assert!(said(&h).contains("Cochez"), "rien de coché doit le dire : {}", said(&h));
    click(&mut h, "NDI");
    assert!(project(&h).ndi_out.enabled, "la case cochée doit rester dans le projet");
    click(&mut h, "Démarrer NDI / OMT");
    match crate::netvideo::Net::Ndi.available() {
        Ok(()) => {
            assert!(engine.is_net(), "{}", said(&h));
            let name = project(&h).ndi_out.name;
            assert!(name.starts_with("LiveCraft test "));
            assert_eq!(engine.net.lock().unwrap()[0].name, name);
            click(&mut h, "Arrêter NDI / OMT");
            assert!(!engine.is_net());
        }
        // Without the runtime, nothing starts and the reason is on screen.
        Err(missing) => {
            assert!(!engine.is_net());
            assert_eq!(said(&h), missing);
        }
    }
    end(h);
}

/// A project whose NDI and OMT senders carry a name no other test run on this
/// machine uses (process id and counter), as a name is taken machine-wide.
fn project_with_unique_net_names() -> Project {
    static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut p = small_project();
    p.ndi_out.name = format!("LiveCraft test {} {n}", std::process::id());
    p.omt_out.name = format!("LiveCraft test {} {n}", std::process::id());
    p
}

/// Stop then Start at once: the sender just stopped is still being torn down,
/// and the new one must not fail on its name ("nom déjà pris").
#[test]
fn a_network_output_starts_again_right_after_it_stops() {
    let mut h = desk(project_with_unique_net_names());
    h.state_mut().settings_open = true;
    h.state_mut().settings_tab = 2;
    h.run_steps(3);
    let engine = h.state().engine.clone();
    let (ndi, omt) =
        (crate::netvideo::Net::Ndi.available().is_ok(), crate::netvideo::Net::Omt.available().is_ok());
    if !ndi && !omt {
        end(h);
        return;
    }
    if ndi {
        click(&mut h, "NDI");
    }
    if omt {
        click(&mut h, "OMT");
    }
    for round in 0..4 {
        click(&mut h, "Démarrer NDI / OMT");
        assert!(engine.is_net(), "tour {round} : le démarrage doit réussir juste après l'arrêt");
        click(&mut h, "Arrêter NDI / OMT");
        assert!(!engine.is_net());
    }
    end(h);
}

/// Files from when the program was called Regie keep working.
#[test]
fn the_old_name_still_opens_old_files() {
    let dir = std::env::temp_dir().join(format!("livecraft-session-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (current, older) = (dir.join("nouvelle.json"), dir.join("ancienne.json"));
    assert_eq!(session_to_read(current.clone(), older.clone()), current, "nothing saved yet");
    std::fs::write(&older, "{}").unwrap();
    assert_eq!(session_to_read(current.clone(), older.clone()), older, "first start after the rename");
    std::fs::write(&current, "{}").unwrap();
    assert_eq!(session_to_read(current.clone(), older), current, "the new one wins from then on");
    let _ = std::fs::remove_dir_all(&dir);

    // A real project file: a file that cannot be read is reported, not asked about.
    let elsewhere = std::env::temp_dir().join(format!("livecraft-ailleurs-{}", std::process::id()));
    std::fs::create_dir_all(&elsewhere).unwrap();
    let old = elsewhere.join("ancienne.regie");
    std::fs::write(&old, serde_json::to_vec(&small_project()).unwrap()).unwrap();
    let mut h = desk(small_project());
    h.state_mut().add_file(&old);
    assert!(h.state().confirm_open.is_some(), "still recognised as a project");
    end(h);
    let _ = std::fs::remove_dir_all(&elsewhere);
}

/// The reported bug: running the tests replaced the person's desk with a
/// test project, as a test desk saved itself where a real run does.
#[test]
fn a_test_desk_never_writes_the_persons_session() {
    let mut h = desk(small_project());
    assert!(h.state().session_file.is_none(), "a test desk keeps no session");
    let file = std::env::temp_dir().join(format!("livecraft-session-{}.json", std::process::id()));
    let _ = std::fs::remove_file(&file);
    // Given a place, the same desk saves there once its autosave is due.
    h.state_mut().session_file = Some(file.clone());
    h.state_mut().last_autosave = Instant::now().checked_sub(Duration::from_secs(31)).unwrap();
    h.run_steps(2);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !file.exists() {
        assert!(Instant::now() < deadline, "the autosave writes where it is told");
        sleep(Duration::from_millis(20));
    }
    end(h);
    let _ = std::fs::remove_file(&file);
}

/// What a double-clicked .livecraft file does: the installer's file type
/// starts LiveCraft with `--project <file>`.
/// Opening a project by name replaces the desk, which the session file held:
/// one copy is kept, and saving a project never leaves it half written.
#[test]
fn opening_a_project_keeps_the_session_and_saving_swaps_atomically() {
    let dir = std::env::temp_dir().join(format!("livecraft-backup-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let session = dir.join("session.json");
    assert!(!super::back_up_session(&session), "nothing to keep");
    std::fs::write(&session, b"first").unwrap();
    assert!(super::back_up_session(&session));
    std::fs::write(&session, b"second").unwrap();
    assert!(super::back_up_session(&session));
    assert_eq!(std::fs::read(dir.join("session.prev.json")).unwrap(), b"second", "the last one is kept");

    let file = dir.join("show.livecraft");
    std::fs::write(&file, b"old").unwrap();
    super::bars::write_beside_then_swap(&file, b"new").unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), b"new");
    assert!(!dir.join("show.livecraft.tmp").exists(), "no leftover");
    let missing = dir.join("no").join("show.livecraft");
    assert!(super::bars::write_beside_then_swap(&missing, b"x").is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// The session another window saved last is copied beside it before this
/// one saves over it; a copy that fails can be made again later.
#[test]
fn the_other_windows_session_is_set_aside_or_tried_again() {
    let dir = std::env::temp_dir().join(format!("livecraft-aside-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let session = dir.join("session.json");
    std::fs::write(&session, b"theirs").unwrap();
    let in_the_way = dir.join("session.20261113-180000.json");
    std::fs::create_dir_all(&in_the_way).unwrap();
    assert!(super::set_aside(&session, "20261113-180000").is_err(), "something in the way");
    std::fs::remove_dir(&in_the_way).unwrap();
    let aside = super::set_aside(&session, "20261113-180000").unwrap();
    assert_eq!(aside, in_the_way);
    assert_eq!(std::fs::read(&aside).unwrap(), b"theirs");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_project_opened_from_explorer_saves_back_to_its_own_file() {
    let dir = std::env::temp_dir().join(format!("livecraft-start-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("emission.livecraft");
    let mut on_disk = small_project();
    on_disk.inputs.iter_mut().find(|i| i.id == 1).unwrap().name = "Caméra du public".into();
    std::fs::write(&file, serde_json::to_vec(&on_disk).unwrap()).unwrap();
    let start = |path: std::path::PathBuf| {
        let path = path.to_string_lossy().into_owned();
        let mut h = Harness::builder()
            .with_size(vec2(2200.0, 1100.0))
            .with_accessibility_check(false)
            .build_eframe(move |cc| App::start(cc, saved(Project::blank()), None, "", Some(path), false));
        h.run_steps(4);
        h
    };

    let mut h = start(file.clone());
    assert!(project(&h).inputs.iter().any(|i| i.name == "Caméra du public"), "the file, not the session");
    h.get_by_label("emission");
    click(&mut h, "Entrée CAM 2");
    // The output bar's record button has the same name; this is the top bar's.
    h.get_all_by_label("Enregistrer")
        .min_by(|a, b| a.rect().top().total_cmp(&b.rect().top()))
        .unwrap()
        .click();
    h.run_steps(3);
    assert!(!h.state().engine.is_recording());
    let back: Project = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(back.preview, Some(2), "saved into the file it came from, without asking where");
    end(h);

    let h = start(dir.join("absente.livecraft"));
    assert!(project(&h).inputs.is_empty(), "the session's desk stays");
    let said = h.state().message.as_ref().map(|(m, _)| m.clone()).unwrap_or_default();
    assert!(said.starts_with("Projet non ouvert"), "{said}");
    assert!(said.contains("absente.livecraft") && said.contains("dernière session"), "{said}");
    end(h);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_project_that_cannot_be_read_names_the_file_and_the_reason() {
    let dir = std::env::temp_dir().join(format!("livecraft-unreadable-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let broken = dir.join("casse.livecraft");
    std::fs::write(&broken, br#"{"inputs": ["#).unwrap();
    let good = dir.join("bon.livecraft");
    std::fs::write(&good, serde_json::to_vec(&small_project()).unwrap()).unwrap();
    let broken_path = broken.to_string_lossy().into_owned();

    // The reader keeps serde's message, with its line and column.
    let err = bars::read_project(&broken_path).unwrap_err();
    assert!(err.contains("line 1") && err.contains("column"), "{err}");
    let msg = bars::unreadable(&broken_path, &err);
    assert!(msg.contains("casse.livecraft") && msg.contains(&err), "{msg}");
    let missing = dir.join("absente.livecraft").to_string_lossy().into_owned();
    let err = bars::read_project(&missing).unwrap_err();
    assert!(bars::unreadable(&missing, &err).contains("absente.livecraft"));
    assert!(bars::read_project(&good.to_string_lossy()).is_ok(), "a valid file still loads");

    // At start, the window says so and keeps the session's desk, as before.
    let mut h = Harness::builder()
        .with_size(vec2(2200.0, 1100.0))
        .with_accessibility_check(false)
        .build_eframe(move |cc| App::start(cc, saved(small_project()), None, "", Some(broken_path), false));
    h.run_steps(4);
    assert!(!project(&h).inputs.is_empty(), "the session's desk stays");
    let said = said(&h);
    assert!(said.contains("casse.livecraft") && said.contains("line 1"), "{said}");
    assert!(said.contains("dernière session"), "{said}");
    end(h);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_dragged_card_lands_just_before_its_target() {
    let mut h = desk(small_project());
    let order = |h: &Harness<'static, App>| -> Vec<u64> { project(h).inputs.iter().map(|i| i.id).collect() };
    let start = order(&h);
    let (a, c) = (start[0], start[2]);
    h.state_mut().move_input(a, c);
    let moved = order(&h);
    assert_eq!(moved[..2], [start[1], a], "forwards");
    h.state_mut().move_input(c, moved[0]);
    assert_eq!(order(&h)[0], c, "backwards");
    end(h);
}

#[test]
fn a_double_click_opens_settings_only_when_the_click_is_harmless() {
    let mut p = small_project();
    p.inputs.iter_mut().find(|i| i.id == 2).unwrap().click = ClickAction::Overlay(0);
    let mut h = desk(p);
    for _ in 0..2 {
        h.get_by_label("Entrée CAM 2").click();
        h.step();
    }
    assert_eq!(h.state().editing, None, "an action on air stays an action");
    assert_eq!(project(&h).overlays[0], None, "on, then off again");
    h.run_steps(12);
    for _ in 0..2 {
        h.get_by_label("Entrée CAM 1").click();
        h.step();
    }
    assert_eq!(h.state().editing, Some(1));
    end(h);
}

#[test]
fn a_dropped_project_asks_first_and_respects_the_padlock() {
    let elsewhere = std::env::temp_dir().join(format!("livecraft-drop-{}", std::process::id()));
    std::fs::create_dir_all(&elsewhere).unwrap();
    let dropped = elsewhere.join("emission.livecraft");
    std::fs::write(&dropped, serde_json::to_vec(&small_project()).unwrap()).unwrap();
    let mut h = desk(small_project());
    h.state_mut().add_file(&dropped);
    assert!(h.state().confirm_open.is_some());
    h.run_steps(2);
    click(&mut h, "Annuler");
    assert!(h.state().confirm_open.is_none());
    assert!(!project(&h).inputs.is_empty(), "the desk is still there");
    h.state().with(|s| s.padlock = true);
    h.state_mut().add_file(std::path::Path::new("C:/ailleurs/emission.vmix"));
    assert!(h.state().confirm_open.is_none());
    h.run_steps(2);
    h.get_by_label("Nouveau").click();
    h.run_steps(2);
    assert!(!h.state().confirm_new, "locked");
    end(h);
    let _ = std::fs::remove_dir_all(&elsewhere);
}

/// Long enough for a window under test to take what it is handed.
const PATIENT: instance::Timing = instance::Timing {
    window: Duration::from_secs(5),
    patience: Duration::from_secs(5),
    startup: Duration::from_secs(5),
};

/// Starts LiveCraft again while `h` is the window open, as a double-click
/// does: true once that start handed its request over and ended.
fn start_again(h: &mut Harness<'static, App>, name: &str, request: instance::Request) -> bool {
    let name = name.to_string();
    let later = std::thread::spawn(move || instance::settle(&name, &request, PATIENT).is_none());
    while !later.is_finished() {
        wait(h, 10);
    }
    h.run_steps(3);
    later.join().unwrap()
}

fn project_file(dir: &std::path::Path, file: &str, camera: &str) -> String {
    let mut p = small_project();
    p.inputs.iter_mut().find(|i| i.id == 1).unwrap().name = camera.into();
    let path = dir.join(file);
    std::fs::write(&path, serde_json::to_vec(&p).unwrap()).unwrap();
    path.to_string_lossy().into_owned()
}

fn shows(h: &Harness<'static, App>, camera: &str) -> bool {
    project(h).inputs.iter().any(|i| i.name == camera)
}

/// A project double-clicked while LiveCraft runs opens in the window already
/// open, with the same care as a project dropped on it.
#[test]
fn a_later_start_opens_its_project_in_the_window_already_open() {
    let dir = std::env::temp_dir().join(format!("livecraft-later-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let public = project_file(&dir, "public.livecraft", "Caméra du public");
    let balcony = project_file(&dir, "balcon.livecraft", "Caméra du balcon");
    // Its own name: neither another test nor a LiveCraft running here answers.
    let name = format!("lc-ui-{}-later", std::process::id());
    let mut h = desk(Project::blank());
    let role = instance::settle(&name, &instance::Request::Show, PATIENT).unwrap();
    let ctx = h.ctx.clone();
    h.state_mut().take_role(&ctx, role);
    assert!(h.state().first.is_some(), "the first window answers later starts");

    assert!(start_again(&mut h, &name, instance::Request::Open(public.clone())));
    assert!(shows(&h, "Caméra du public"), "an empty desk takes it at once");
    assert_eq!(h.state().current_file.as_deref(), Some(public.as_str()), "and saves back to it");

    assert!(start_again(&mut h, &name, instance::Request::Open(balcony.clone())));
    assert_eq!(h.state().confirm_open.as_deref(), Some(balcony.as_str()), "a desk in use asks first");
    assert!(shows(&h, "Caméra du public"), "nothing replaced before the answer");
    // The top bar's menu has the same name; this is the question's button.
    h.get_all_by_label("Ouvrir").max_by(|a, b| a.rect().top().total_cmp(&b.rect().top())).unwrap().click();
    h.run_steps(3);
    assert!(shows(&h, "Caméra du balcon"));

    h.state().with(|s| s.padlock = true);
    assert!(start_again(&mut h, &name, instance::Request::Open(public)));
    assert!(h.state().confirm_open.is_none(), "never past the padlock");
    let said = h.state().message.as_ref().map(|(m, _)| m.clone()).unwrap_or_default();
    assert!(said.starts_with("Verrouillé"), "{said}");
    assert!(
        start_again(&mut h, &name, instance::Request::Show),
        "a start without a project only brings it forward"
    );
    assert!(shows(&h, "Caméra du balcon"));
    end(h);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A window started while another one holds the session: it does not save
/// over that session and says so. The other one's session, saved as it
/// closed, is set up here.
fn second_window(tag: &str) -> (Harness<'static, App>, instance::First, std::path::PathBuf) {
    let name = format!("lc-ui-{}-{tag}", std::process::id());
    let frozen = instance::Timing { window: Duration::from_millis(300), ..PATIENT };
    let first = instance::First::claim(&name, frozen).unwrap();
    // Free to take requests, yet taking none: frozen.
    first.set_ready();
    let Some(role @ instance::Role::Second(_)) = instance::settle(&name, &instance::Request::Show, frozen)
    else {
        panic!("runs on its own");
    };
    let dir = std::env::temp_dir().join(format!("livecraft-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let session = dir.join("session.json");
    let mut theirs = small_project();
    theirs.inputs.iter_mut().find(|i| i.id == 1).unwrap().name = "Caméra de l'autre".into();
    saved(theirs).store(&session);

    let mut h = desk(small_project());
    h.state_mut().session_file = Some(session.clone());
    let ctx = h.ctx.clone();
    h.state_mut().take_role(&ctx, role);
    h.run_steps(2);
    assert!(h.state().session_file.is_none(), "neither saved as it goes nor on closing");
    h.get_by_label("Session non enregistrée");
    (h, first, session)
}

/// The other window closes: this one takes the session back. It asks every
/// few seconds, as the name can take a moment to go free; here at once, again
/// and again.
fn other_window_closes(h: &mut Harness<'static, App>, first: instance::First) {
    drop(first);
    let deadline = Instant::now() + Duration::from_secs(10);
    while h.state().first.is_none() && Instant::now() < deadline {
        h.state_mut().second.as_mut().unwrap().second.ask_now();
        h.run_steps(1);
        std::thread::sleep(Duration::from_millis(20));
    }
    h.run_steps(1);
    assert!(h.state().first.is_some(), "later starts come here now");
    assert!(h.query_by_label("Session non enregistrée").is_none());
}

fn said(h: &Harness<'static, App>) -> String {
    h.state().message.as_ref().map(|(m, _)| m.clone()).unwrap_or_default()
}

/// This desk stays, worked on or not: it may be on air. The other window's
/// last save is copied aside first, never silently overwritten.
#[test]
fn a_second_window_keeps_its_desk_and_sets_the_other_ones_session_aside() {
    let (mut h, first, session) = second_window("aside");
    click(&mut h, "Entrée CAM 2");
    other_window_closes(&mut h, first);
    assert!(!shows(&h, "Caméra de l'autre"), "never replaced by the other one's");
    assert_eq!(h.state().session_file.as_ref(), Some(&session));
    assert_eq!(project(&h).preview, Some(2), "this desk stays");
    let aside: Vec<_> = std::fs::read_dir(session.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p != &session && p.extension().is_some_and(|e| e == "json"))
        .collect();
    assert_eq!(aside.len(), 1, "{aside:?}");
    assert_eq!(
        std::fs::read(&aside[0]).unwrap(),
        std::fs::read(&session).unwrap(),
        "a copy of what it saved"
    );
    let name = aside[0].file_name().unwrap().to_string_lossy().into_owned();
    assert!(said(&h).contains(&name), "says where: {}", said(&h));
    end(h);
    let _ = std::fs::remove_dir_all(session.parent().unwrap());
}

/// Closing saves the session, then lets the name go before the outputs
/// stop, which can take a while: a start meanwhile becomes the first and
/// finds the session saved, instead of waiting on a window that will not
/// answer.
#[test]
fn a_closing_window_lets_a_later_start_take_over_at_once() {
    let name = format!("lc-ui-{}-closing", std::process::id());
    let mut h = desk(small_project());
    let role = instance::settle(&name, &instance::Request::Show, PATIENT).unwrap();
    let ctx = h.ctx.clone();
    h.state_mut().take_role(&ctx, role);
    assert!(h.state().first.is_some());
    eframe::App::on_exit(h.state_mut(), None);
    assert!(h.state().first.is_none(), "let go on closing");
    let started = Instant::now();
    assert!(matches!(
        instance::settle(&name, &instance::Request::Show, PATIENT),
        Some(instance::Role::First(_))
    ));
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
}

#[test]
fn simple_mode_shows_inputs_whatever_tab_was_chosen() {
    let mut h = desk(small_project());
    h.state_mut().tab = Some(21);
    h.run_steps(3);
    assert!(h.query_by_label("Entrée CAM 1").is_none());
    click(&mut h, "Simple");
    assert!(h.query_by_label("Entrée CAM 1").is_some());
    end(h);
}

#[test]
fn a_moving_setting_restarts_its_source_once_it_settles() {
    let mut h = desk(small_project());
    let first = h.state().engine.rt(1).unwrap();
    for _ in 0..5 {
        h.state_mut().queue_restart(1, true);
        h.run_steps(1);
    }
    assert!(Arc::ptr_eq(&first, &h.state().engine.rt(1).unwrap()), "still moving");
    wait(&mut h, 300);
    assert!(!Arc::ptr_eq(&first, &h.state().engine.rt(1).unwrap()), "settled");
    assert!(h.state().pending_restart.is_none());
    end(h);
}

// Hardware decoding exists on Windows only.
#[cfg(windows)]
#[test]
fn turning_off_the_card_moves_running_streams_to_software_only() {
    // A listening stream waits for a sender, so its decoder stays as started.
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let url = format!("tcp://127.0.0.1:{port}?listen=1");
    let mut p = small_project();
    p.inputs.push(Input::new(40, "Flux", Kind::Network { url, buffer_ms: 0 }));
    let mut h = desk(p);
    let engine = h.state().engine.clone();
    let on_card = |e: &Engine| e.rt(40).unwrap().hardware.load(Ordering::Relaxed);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !on_card(&engine) {
        assert!(Instant::now() < deadline, "a stream starts on the card");
        wait(&mut h, 20);
    }
    let clock = engine.rt(14).unwrap();
    h.state_mut().settings_open = true;
    h.state_mut().settings_tab = 1;
    h.run_steps(3);

    click(&mut h, "Décodage par la carte graphique");
    assert!(!project(&h).hardware_decoding, "saved with the project");
    wait(&mut h, 300);
    assert!(!on_card(&engine), "the running stream must restart in software");
    assert!(Arc::ptr_eq(&clock, &engine.rt(14).unwrap()), "a clock has nothing to decode and must not blink");

    click(&mut h, "Décodage par la carte graphique");
    assert!(project(&h).hardware_decoding);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !on_card(&engine) {
        assert!(Instant::now() < deadline, "back on the card");
        wait(&mut h, 20);
    }
    end(h);
}

#[test]
fn loading_a_project_leaves_nothing_of_the_last_one() {
    let mut h = desk(small_project());
    {
        let app = h.state_mut();
        app.editing = Some(2);
        app.tab = Some(1);
        app.multi_ids.push(2);
        app.external_route = Route::Input(2);
        app.engine.load_project(Project::blank());
        app.after_load(None, None);
    }
    h.run_steps(3);
    let app = h.state();
    assert_eq!((app.editing, app.tab), (None, None));
    assert!(app.multi_ids.is_empty());
    assert_eq!(app.external_route, Route::Output);
    end(h);
}

/// A scene added from the menu used to flash its settings and close them at
/// once, as that frame's copy of the project did not have it yet.
#[test]
fn an_input_added_from_the_menu_keeps_its_settings_open() {
    let mut h = desk(small_project());
    click(&mut h, "Ajouter une entrée");
    click(&mut h, "Scène (couches)");
    let added = project(&h).inputs.last().map(|i| i.id);
    assert!(added.is_some_and(|id| id > 16), "a scene was added");
    h.run_steps(3);
    assert_eq!(h.state().editing, added);
    end(h);
}

/// Made from the menu, pointed at a camera and given its time in the settings
/// that open with it: the delay then shows that camera. Its list of sources
/// never offers the delay itself.
#[test]
fn a_video_delay_is_added_from_the_menu_and_shows_its_source() {
    let mut h = desk(small_project());
    click(&mut h, "Ajouter une entrée");
    click(&mut h, "Retard vidéo");
    let added = project(&h).inputs.iter().find(|i| matches!(i.kind, Kind::VideoDelay { .. })).map(|i| i.id);
    let delay = added.expect("the menu adds a video delay");
    h.run_steps(3);
    assert_eq!(h.state().editing, Some(delay), "its settings open at once");
    let named_delay = |h: &Harness<'static, App>| h.query_all_by_label("Retard vidéo").count();
    let before = named_delay(&h);
    click(&mut h, "Source du retard");
    assert_eq!(named_delay(&h), before, "not offered as its own source");
    click(&mut h, "CAM 2");
    h.get_by_role_and_label(egui::accesskit::Role::Slider, "Retard").set_value_accesskit(250.0);
    h.run_steps(3);
    let kind = project(&h).inputs.iter().find(|i| i.id == delay).unwrap().kind.clone();
    assert_eq!(kind, Kind::VideoDelay { source: Some(2), ms: 250 });
    let (engine, camera) = (h.state().engine.clone(), h.state().engine.rt(2).unwrap());
    // As generous as the other media tests (see `until`): the mixer shares
    // the machine with every other test, and with builds.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let rt = engine.rt(delay).expect("the delay keeps its place on the desk");
        // Some(true): a picture the camera showed earlier, not its live one.
        let late = rt.latest().map(|f| camera.latest().is_none_or(|live| !Arc::ptr_eq(&f, &live)));
        if late == Some(true) && rt.seq() > 10 {
            break;
        }
        let shown = match late {
            None => "nothing",
            Some(false) => "the camera's live picture",
            Some(true) => "a late picture",
        };
        assert!(
            Instant::now() < deadline,
            "after 30 s the delay of camera 2 shows {shown}, having changed {} times (11 wanted)",
            rt.seq()
        );
        wait(&mut h, 30);
    }
    end(h);
}

/// Every function by name, on the real engine. What needs an output or writes
/// files is left to the end-to-end run.
#[test]
fn every_named_function_is_known_and_leaves_the_desk_working() {
    use crate::functions::NAMES;
    let h = desk(small_project());
    let engine = h.state().engine.clone();
    let writes = [
        "StartRecording",
        "StartStopRecording",
        "StartMultiCorder",
        "StartStopMultiCorder",
        "StartSRTOutput",
    ];
    for name in NAMES.iter().filter(|n| !writes.contains(n) && **n != "RemoveInput") {
        for value in ["1", "50", "A", ""] {
            let a = Args::new().input("2").value(value);
            if let Err(e) = engine.call(name, &a) {
                assert!(!e.contains("Fonction inconnue"), "{name} : {e}");
            }
        }
    }
    for name in
        ["CUT", "fade", "overlayinput1last", "OVERLAYINPUTALLOFF", "transition1", "stinger1", "quickplay"]
    {
        let a = Args::new().input("2");
        if let Err(e) = engine.call(name, &a) {
            assert!(!e.contains("Fonction inconnue"), "{name} : {e}");
        }
    }
    assert!(engine.call("PasUneFonction", &Args::new()).is_err());
    assert!(engine.call("OverlayInput9", &Args::new().input("2")).is_err());
    engine.call("RemoveInput", &Args::new().input("2")).unwrap();
    assert!(engine.state.lock().unwrap().input(2).is_none());
    end(h);
}

/// A presentation dropped on the desk becomes a PowerPoint input, and the
/// card's buttons walk through its slides without going past either end.
/// Needs PowerPoint or LibreOffice; skipped where neither is installed.
#[test]
fn a_presentation_is_added_and_its_card_buttons_turn_the_slides() {
    if crate::slides::Converter::find().is_none() {
        eprintln!("ni PowerPoint ni LibreOffice : essai sauté");
        return;
    }
    const COLOURS: [[u8; 3]; 3] = [[230, 20, 20], [20, 200, 40], [30, 40, 220]];
    let dir = std::env::temp_dir().join(format!("livecraft-ui-deck-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let deck = dir.join("Conférence.pptx");
    crate::slides::write_test_deck(&deck, &COLOURS);
    let mut p = Project::blank();
    p.out_w = 320;
    p.out_h = 180;
    let mut h = desk(p);
    h.state_mut().add_file(&deck);
    h.run_steps(2);
    let input = project(&h).inputs.last().cloned().unwrap();
    assert!(matches!(&input.kind, Kind::PowerPoint { path } if path.ends_with("Conférence.pptx")));
    let rt = h.state().engine.rt(input.id).unwrap();
    let on_screen = |want: usize| {
        let f = rt.latest()?;
        let at = (f.h / 2 * f.w + f.w / 2) * 4;
        let near = f.data[at..at + 3].iter().zip(COLOURS[want]).all(|(a, b)| a.abs_diff(b) < 12);
        Some(near && rt.item.load(Ordering::Relaxed) as usize == want)
    };
    let until = |h: &mut Harness<'static, App>, what: &str, secs: u64, want: usize| {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while on_screen(want) != Some(true) || rt.items.load(Ordering::Relaxed) != 3 {
            let failed = rt.status().filter(|s| s.contains("illisible") || s.contains("arrêté"));
            assert!(failed.is_none(), "{what} : {failed:?}");
            assert!(Instant::now() < deadline, "{what} : {:?}", rt.status());
            wait(h, 50);
        }
    };
    // A first start of the converter can take a while.
    until(&mut h, "première diapositive", 180, 0);
    assert!(h.query_by_label("1/3").is_some(), "the card counts the slides");
    click(&mut h, "Diapositive suivante Conférence");
    until(&mut h, "deuxième diapositive", 5, 1);
    click(&mut h, "Diapositive suivante Conférence");
    until(&mut h, "troisième diapositive", 5, 2);
    click(&mut h, "Diapositive suivante Conférence");
    wait(&mut h, 200);
    until(&mut h, "toujours la dernière", 1, 2);
    click(&mut h, "Diapositive précédente Conférence");
    until(&mut h, "retour à la deuxième", 5, 1);
    assert!(h.query_by_label("2/3").is_some());
    end(h);
    let _ = std::fs::remove_dir_all(dir);
}

fn preview_red_at(h: &Harness<'static, App>, x: f32, y: f32) -> Option<bool> {
    let f = h.state().engine.preview.lock().unwrap().clone()?;
    let i = (((y * f.h as f32) as usize) * f.w + (x * f.w as f32) as usize) * 4;
    Some(f.data[i] > 150 && f.data[i + 1] < 80 && f.data[i + 2] < 80)
}

/// Made from the menu, given a presenter from its settings, then sent from
/// the wide shot to the close-up with the card's button: the camera must
/// move there over time, not cut, and the preview must show it.
#[test]
fn a_virtual_set_is_made_from_the_menu_and_its_camera_glides_between_presets() {
    let mut p = Project::blank();
    p.out_w = 320;
    p.out_h = 180;
    p.inputs = vec![Input::new(1, "Présentatrice", Kind::Solid { color: [200, 30, 30] })];
    let mut h = desk(p);
    click(&mut h, "Ajouter une entrée");
    click(&mut h, "Plateau virtuel");
    let set = project(&h).inputs.iter().find(|i| matches!(i.kind, Kind::VirtualSet { .. })).map(|i| i.id);
    let set = set.expect("the menu adds a virtual set");
    assert_eq!(h.state().editing, Some(set), "its settings open at once");
    click(&mut h, "Ajouter un présentateur");
    let layers = project(&h).inputs.iter().find(|i| i.id == set).unwrap().layers.clone();
    assert_eq!(layers.iter().map(|l| l.input).collect::<Vec<_>>(), vec![1]);
    h.state_mut().editing = None;
    h.run_steps(2);

    click(&mut h, "Entrée Plateau virtuel");
    let deadline = Instant::now() + Duration::from_secs(5);
    // Wide shot: the presenter stands in the middle, the decor beside her.
    while preview_red_at(&h, 0.5, 0.5) != Some(true) {
        assert!(Instant::now() < deadline, "the set never reached the preview");
        wait(&mut h, 20);
    }
    assert_eq!(preview_red_at(&h, 0.1, 0.5), Some(false));

    click(&mut h, "Caméra 3 Plateau virtuel");
    let moving = h.state().with(|s| s.set_moves.contains_key(&set));
    assert!(moving, "the camera moves rather than cuts");
    let kind = project(&h).inputs.iter().find(|i| i.id == set).unwrap().kind.clone();
    assert!(matches!(kind, Kind::VirtualSet { camera: 2, .. }));
    let deadline = Instant::now() + Duration::from_secs(5);
    while h.state().with(|s| s.set_moves.contains_key(&set)) || preview_red_at(&h, 0.1, 0.5) != Some(true) {
        assert!(Instant::now() < deadline, "the close-up never arrived");
        wait(&mut h, 20);
    }
    end(h);
}

/// Generous: other tests and builds share the machine, and a DVD title takes a moment to open.
fn until(h: &mut Harness<'static, App>, what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "attendu sans succès : {what}");
        wait(h, 30);
    }
}

/// Dropping a disc's VIDEO_TS folder makes a DVD input, whose card and
/// settings step through chapters and switch titles.
#[test]
fn a_dropped_dvd_folder_plays_and_steps_through_chapters() {
    use crate::playtest::{BLUE, GREEN, RED, centre, near};
    let dir = std::env::temp_dir().join(format!("livecraft-dvd-ui-{}", std::process::id()));
    let Some(disc) = crate::playtest::dvd_fixture(&dir.to_string_lossy()).unwrap() else {
        eprintln!("ignoré : dvdauthor ou le démultiplexeur dvdvideo manque");
        return;
    };
    // An empty desk, so the new card is on screen to be clicked.
    let mut p = Project::blank();
    p.out_w = 320;
    p.out_h = 180;
    let mut h = desk(p);
    h.state_mut().add_file(&std::path::Path::new(&disc).join("VIDEO_TS"));
    h.run_steps(3);
    let input = project(&h).inputs.last().cloned().unwrap();
    assert_eq!(input.kind, Kind::Dvd { path: disc.clone(), title: 1 }, "the disc, not the VIDEO_TS folder");
    assert_eq!(input.name, "disque");
    let rt = h.state().engine.rt(input.id).unwrap();
    until(&mut h, "trois chapitres en rouge", || {
        rt.items.load(Ordering::Relaxed) == 3 && near(centre(&rt), RED)
    });
    let on = |rt: &crate::sources::InputRt, n: u64, colour| {
        rt.item.load(Ordering::Relaxed) == n && near(centre(rt), colour)
    };
    click(&mut h, "Chapitre suivant disque");
    until(&mut h, "chapitre 2 en vert", || on(&rt, 1, GREEN));
    click(&mut h, "Chapitre précédent disque");
    until(&mut h, "retour au chapitre 1", || on(&rt, 0, RED));
    h.state_mut().editing = Some(input.id);
    h.state_mut().edit_tab = 0;
    h.run_steps(3);
    click(&mut h, "Chapitre 3");
    until(&mut h, "chapitre 3 en bleu", || on(&rt, 2, BLUE));
    click(&mut h, "Titre du DVD");
    click(&mut h, "Titre 2 : 1 chapitre(s), 00:02");
    let engine = h.state().engine.clone();
    until(&mut h, "le titre 2 en blanc", || {
        engine.rt(input.id).is_some_and(|rt| near(centre(&rt), [255, 255, 255]))
    });
    assert_eq!(project(&h).inputs.last().unwrap().kind, Kind::Dvd { path: disc, title: 2 });
    end(h);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Text on screen that only the French catalog holds: after a switch to English, any of it
/// still showing was kept from before the switch.
fn french_left(h: &Harness<'static, App>) -> Vec<String> {
    use crate::i18n::{Lang, entries};
    let english: std::collections::HashSet<&str> = entries(Lang::En).map(|(_, text)| text).collect();
    let english_of: HashMap<&str, &str> = entries(Lang::En).collect();
    let french_only: std::collections::HashSet<&str> = entries(Lang::Fr)
        // Language names stay in their own language on purpose.
        .filter(|(key, _)| !key.starts_with("language."))
        .filter(|(key, text)| english_of.get(key) != Some(text) && !english.contains(text))
        .map(|(_, text)| text)
        .collect();
    let found = std::cell::RefCell::new(Vec::new());
    let _ = h
        .query_all_by(|node| {
            let shown = if node.role() == egui::accesskit::Role::Label { node.value() } else { node.label() };
            if let Some(text) = shown.filter(|t| french_only.contains(t.as_str())) {
                found.borrow_mut().push(text);
            }
            false
        })
        .count();
    found.into_inner()
}

/// The language is picked in the settings and changes the whole window at once; the window
/// that was open stays open on its tab, and the choice is what gets saved.
#[test]
fn choosing_english_in_the_settings_changes_the_window_at_once() {
    // Demo names follow the language they were created in; English ones keep the search
    // below about what the window itself says.
    crate::i18n::set_language(crate::i18n::Lang::En);
    let mut h = desk(small_project());
    click(&mut h, "Réglages");
    click(&mut h, "Options");
    assert!(h.query_by_label("Coupe").is_some());
    click(&mut h, "English");
    assert!(h.state().settings_open, "the settings window is still open");
    assert_eq!(h.state().settings_tab, 1, "on the same tab");
    assert_eq!(h.state().saved.language, "en");
    assert_eq!(french_left(&h), Vec::<String>::new(), "French left on screen");
    assert!(h.query_by_label("Coupe").is_none());
    click(&mut h, "Input CAM 3");
    click(&mut h, "Cut");
    assert_eq!(project(&h).program, Some(3), "the English buttons work");
    click(&mut h, "Français");
    assert_eq!(h.state().saved.language, "fr");
    assert!(h.query_by_label("Coupe").is_some(), "and back");
    end(h);
}

/// Sessions saved before the choice existed open in the system's language.
#[test]
fn an_older_session_without_a_language_still_opens() {
    let saved: Saved = serde_json::from_str(r#"{"record_dir":"D:/videos"}"#).unwrap();
    assert_eq!(saved.record_dir, "D:/videos");
    assert_eq!(saved.language, "");
    let again: Saved =
        serde_json::from_str(&serde_json::to_string(&Saved { language: "en".into(), ..saved }).unwrap())
            .unwrap();
    assert_eq!(again.language, "en");
}

/// A check that finds a newer version says so at the right of the status line; the
/// notice opens that version's page, and once put away it stays away for that version.
#[test]
fn a_newer_release_is_announced_until_put_away() {
    static OPENED: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let mut h = desk(small_project());
    assert!(h.state().update_at.is_none(), "tests never ask GitHub");
    h.state_mut().open_in_browser = |url| OPENED.lock().unwrap().push(url.into());
    let notice = "LiveCraft 99.0.0 est disponible";
    h.state_mut().saved.updates.checked_by = crate::update::CURRENT.into();
    assert!(h.query_by_label(notice).is_none());

    // As the check's thread hands its answer over.
    let answer = r#"[{"tag_name": "v100.0.0", "draft": true}, {"tag_name": "v99.0.0", "prerelease": false}]"#;
    let newest = crate::update::newest(answer, crate::update::CURRENT);
    *h.state().update_answer.lock().unwrap() = Some(newest);
    h.run_steps(3);
    click(&mut h, notice);
    assert_eq!(*OPENED.lock().unwrap(), ["https://github.com/Wiibleyde/LiveCraft/releases/tag/v99.0.0"]);

    click(&mut h, "Masquer pour cette version");
    assert!(h.query_by_label(notice).is_none());
    assert_eq!(h.state().saved.updates.dismissed, "99.0.0");
    end(h);
}

/// Settings, About shows the running version and what the last check found, and
/// turns the check at start off.
#[test]
fn about_tells_the_version_and_turns_the_check_off() {
    let mut h = desk(small_project());
    let u = &mut h.state_mut().saved.updates;
    u.found = Some("99.0.0".into());
    u.checked_at = Some(1_800_000_000);
    u.checked_by = crate::update::CURRENT.into();
    u.dismissed = "99.0.0".into();
    click(&mut h, "Réglages");
    click(&mut h, "À propos");
    h.get_by_label(&format!("Version {}", crate::update::CURRENT));
    assert!(h.query_by_label_contains(" : LiveCraft 99.0.0 est disponible.").is_some(), "even put away");
    // The test app's browser does nothing and its check never reaches the network.
    click(&mut h, "Ouvrir la page de cette version");
    click(&mut h, "Vérifier maintenant");
    for _ in 0..100 {
        h.run_steps(2);
        if h.state().update_checking == updates::Checking::Idle {
            break;
        }
        sleep(Duration::from_millis(20));
    }
    assert_eq!(h.state().update_checking, updates::Checking::Idle);
    assert_eq!(h.state().saved.updates.found, None, "the stand-in found nothing");
    assert!(h.state().saved.updates.check);
    click(&mut h, "Rechercher les mises à jour au démarrage");
    assert!(!h.state().saved.updates.check);
    end(h);
}

/// Sessions saved before the update check existed have it on.
#[test]
fn an_older_session_checks_for_updates() {
    let saved: Saved = serde_json::from_str(r#"{"record_dir":"D:/videos","language":"fr"}"#).unwrap();
    assert!(saved.updates.check);
    assert_eq!(saved.updates.checked_at, None);
}

/// For what sits low in a scrolled window: a click lands where it is shown.
fn click_shown(h: &mut Harness<'static, App>, label: &str) {
    h.get_by_label(label).scroll_to_me();
    h.run_steps(3);
    click(h, label);
}

fn settle(h: &mut Harness<'static, App>, what: &str, ok: impl Fn(&Harness<'static, App>) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ok(h) {
        assert!(Instant::now() < deadline, "{what}");
        wait(h, 40);
    }
}

/// A plug-in picked from the list joins the input's chain and really treats
/// its sound: turning its gain down turns the meter down by as much, and
/// bypassing or removing it gives the sound back.
#[test]
fn a_plugin_added_in_the_audio_settings_treats_the_sound() {
    use crate::plugins::{Owner, tests::test_plugin};
    const TONE: u64 = 16;
    let mut h = desk(small_project());
    h.state().engine.plugins.set_catalog(vec![test_plugin()]);
    let peak = |h: &Harness<'static, App>| h.state().engine.rt(TONE).unwrap().peak();
    let chain = |h: &Harness<'static, App>| {
        project(h).inputs.iter().find(|i| i.id == TONE).unwrap().audio.plugins.clone()
    };
    settle(&mut h, "the test tone plays", |h| peak(h) > 0.01);
    let untreated = peak(&h);

    h.state_mut().editing = Some(TONE);
    h.state_mut().edit_tab = 8;
    h.run_steps(3);
    click_shown(&mut h, "Ajouter un plug-in");
    click(&mut h, "LiveCraft Test Gain");
    let slots = chain(&h);
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0].id, "org.livecraft.test-gain");
    let key = slots[0].key;
    let view = move |h: &Harness<'static, App>| h.state().engine.plugins.view(Owner::Input(TONE), key);
    settle(&mut h, "the plug-in starts", |h| view(h).is_some_and(|v| v.running));
    h.run_steps(3);
    h.get_by_label("Latence : 32 échantillons (0.7 ms)");

    // As a screen reader or a typed value would set it.
    h.get_by_label("Gain").set_value_accesskit(-20.0);
    h.run_steps(3);
    let gain_db = |h: &Harness<'static, App>| view(h).unwrap().params[0].value as f32;
    settle(&mut h, "the plug-in takes the new gain", |h| (gain_db(h) + 20.0).abs() < 0.01);
    let expected = untreated * 0.1;
    settle(&mut h, "the meter follows the plug-in's gain", |h| (peak(h) - expected).abs() < expected * 0.1);
    settle(&mut h, "the state reaches the project", |h| !chain(h)[0].state.is_empty());

    click_shown(&mut h, "Actif LiveCraft Test Gain");
    assert!(chain(&h)[0].bypass);
    settle(&mut h, "bypass gives the sound back", |h| (peak(h) - untreated).abs() < untreated * 0.05);

    click_shown(&mut h, "Retirer LiveCraft Test Gain");
    assert!(chain(&h).is_empty());
    settle(&mut h, "the plug-in is let go", |h| view(h).is_none());
    end(h);
}

/// A network input that stops sending pictures gets a red frame and a
/// counter on its card; a still image beside it stays as it was.
#[test]
fn a_card_shows_when_a_live_input_sends_no_pictures() {
    let mut p = small_project();
    p.inputs.clear();
    p.inputs.push(Input::new(1, "Réseau", Kind::Network { url: "udp://127.0.0.1:9".into(), buffer_ms: 0 }));
    p.inputs.push(Input::new(2, "Fixe", Kind::Bars));
    (p.program, p.preview) = (Some(2), Some(2));
    let mut h = desk(p);
    let net = h.state().engine.rt(1).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !net.signal_is_watched() {
        assert!(Instant::now() < deadline, "le mélangeur n'a pas surveillé l'entrée réseau");
        wait(&mut h, 20);
    }
    assert_eq!(net.no_signal_secs(), None, "nothing to say yet");
    net.age_picture(12_000);
    wait(&mut h, 50);
    assert_eq!(net.no_signal_secs(), Some(12));
    assert_eq!(h.state().engine.rt(2).unwrap().no_signal_secs(), None);
    // The card draws the frame and the counter, in the language of the desk.
    assert_eq!(t!("inputs.no_signal", secs = 12), "Aucun signal 12 s");
    net.publish(crate::frame::Frame::solid(2, 2, [5, 5, 5]));
    wait(&mut h, 50);
    assert_eq!(net.no_signal_secs(), None);
    end(h);
}

/// A camera's video mode is picked from the list its device gave, with real
/// clicks; the choice is saved with the input and the note says what was
/// opened. The list is put in the cache by hand: no device is asked.
#[cfg(windows)]
#[test]
fn a_camera_mode_is_picked_from_the_list_and_saved() {
    let device = "Caméra d'essai pour le mode";
    crate::capture_mode::seed(
        device,
        crate::capture_mode::parse_options(
            "[dshow @ 0] pixel_format=yuyv422  min s=1280x720 fps=30 max s=1280x720 fps=30\n\
             [dshow @ 0] pixel_format=yuyv422  min s=640x480 fps=30 max s=640x480 fps=30\n",
        ),
    );
    let mut p = small_project();
    p.inputs.push(Input::new(
        100,
        "Caméra",
        Kind::Camera { device: device.into(), ptz_host: String::new(), mode: String::new() },
    ));
    let mut h = desk(p);
    h.state_mut().editing = Some(100);
    h.run_steps(3);
    let mode = |h: &Harness<'static, App>| match project(h).inputs.iter().find(|i| i.id == 100).unwrap().kind
    {
        Kind::Camera { ref mode, .. } => mode.clone(),
        _ => unreachable!(),
    };
    assert_eq!(mode(&h), "", "automatic until one is picked");
    let picker = h
        .get_all_by_role(egui::accesskit::Role::ComboBox)
        .find(|c| c.value().as_deref() == Some("Automatique"));
    picker.expect("the mode picker").click();
    h.run_steps(3);
    h.get_by_label("640x480@30").click();
    h.run_steps(3);
    assert_eq!(mode(&h), "640x480@30");

    // The input restarts on its choice and says what it opened; the show is
    // 320x180, so this mode differs from it. A device that is not there
    // refuses it, and then the note says the device's own mode was used.
    let rt = h.state().engine.rt(100).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let note = loop {
        if let Some(note) = rt.note() {
            break note;
        }
        assert!(Instant::now() < deadline, "no note about the mode");
        wait(&mut h, 20);
    };
    assert!(note.starts_with("Ouverte"), "{note}");
    assert!(
        note.contains("640x480 30 i/s") || note.contains("propre à l'appareil"),
        "the note names the mode opened, or says it was refused: {note}"
    );
    // Whichever it is by now, the window shows it under the picker.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        wait(&mut h, 20);
        let now = rt.note().unwrap_or_default();
        if h.query_by_label(&now).is_some() {
            break;
        }
        assert!(Instant::now() < deadline, "the note is not shown under the picker: {now}");
    }
    end(h);
}

/// A stream that dropped says so once, in the status line: the Stream button
/// keeps its name.
#[test]
fn a_reconnecting_stream_is_said_once_not_on_the_button_too() {
    let mut h = desk(small_project());
    assert_eq!(h.query_all_by_label_contains("Reconnexion").count(), 0);
    h.state().engine.pretend_stream_reconnecting();
    h.run_steps(4);
    assert_eq!(h.query_all_by_label_contains("Reconnexion").count(), 1, "said more than once");
    assert!(h.query_all_by_label_contains("Diffuser").count() >= 1, "the button lost its name");
    end(h);
}
