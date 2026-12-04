//! What the saved data must keep doing as the program changes.

use crate::model::*;

/// A file saved by an earlier version has fewer fields, and must still open.
#[test]
fn older_files_keep_opening() {
    let mut v = serde_json::to_value(Project::sample()).unwrap();
    let p = v.as_object_mut().unwrap();
    p.remove("overlay_last");
    p.remove("layer_templates");
    p.remove("hardware_decoding");
    p.remove("master_plugins");
    for bus in p["buses"].as_array_mut().unwrap() {
        bus.as_object_mut().unwrap().remove("plugins");
    }
    p.remove("ndi_out");
    p.remove("omt_out");
    // Outputs saved before they had a size and rate of their own.
    for list in ["records", "streams", "srt"] {
        for output in p[list].as_array_mut().unwrap() {
            let o = output.as_object_mut().unwrap();
            o.remove("size");
            o.remove("rate_div");
        }
    }
    for input in p["inputs"].as_array_mut().unwrap() {
        let i = input.as_object_mut().unwrap();
        i.remove("auto_pause");
        i.remove("deinterlace");
        let audio = i["audio"].as_object_mut().unwrap();
        audio.remove("delay_ms");
        audio.remove("plugins");
        if let Some(title) = i["kind"].get_mut("Title").and_then(|t| t.as_object_mut()) {
            title.remove("font");
            title.remove("size");
        }
    }
    let back: Project = serde_json::from_value(v).unwrap();
    assert_eq!(back.inputs.len(), Project::sample().inputs.len());
    assert!(back.hardware_decoding, "the card helps unless someone turned it off");
    assert_eq!(back.ndi_out, NetOutCfg::default(), "les sorties réseau restent éteintes");
    assert!(!back.omt_out.enabled);
    assert!(
        back.inputs.iter().all(|i| i.deinterlace == Deinterlace::Auto),
        "a camera is looked at by default"
    );
    // Such outputs are made at the project's size and rate, as they were.
    let own = |size: &str, div: u32| (size.is_empty(), div);
    assert!(back.records.iter().all(|r| own(&r.size, r.rate_div) == (true, 1)));
    assert!(back.streams.iter().all(|s| own(&s.size, s.rate_div) == (true, 1)));
    assert!(back.srt.iter().all(|s| own(&s.size, s.rate_div) == (true, 1)));
}

#[test]
fn deinterlacing_is_saved_and_only_sources_that_have_it_offer_it() {
    let json = r#"{"inputs":[{"id":1,"name":"Cam","kind":{"Camera":{"device":"x","ptz_host":""}},"deinterlace":"On"}]}"#;
    let p: Project = serde_json::from_str(json).unwrap();
    assert_eq!(p.inputs[0].deinterlace, Deinterlace::On);
    let back: Project = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
    assert_eq!(back.inputs[0].deinterlace, Deinterlace::On);
    let kind = Kind::Camera { device: "x".into(), ptz_host: String::new(), mode: String::new() };
    let before = Input::new(1, "A", kind);
    assert_eq!(before.deinterlace, Deinterlace::Off, "a new camera starts Off: Auto costs it a quarter core");
    let mut after = before.clone();
    after.deinterlace = Deinterlace::Auto;
    // An editor writes it back.
    let mut current = before.clone();
    current.merge_changes(&before, after);
    assert_eq!(current.deinterlace, Deinterlace::Auto);
    assert!(before.kind.can_deinterlace());
    for k in [Kind::Bars, Kind::Screen, Kind::Clock, Kind::Ndi { source: String::new() }] {
        assert!(!k.can_deinterlace(), "{k:?}");
    }
}

#[test]
fn an_editor_only_writes_what_it_changed() {
    let before = Input::new(1, "A", Kind::Bars);
    let mut after = before.clone();
    after.name = "B".into();
    let mut live = before.clone();
    live.audio.muted = true;
    live.merge_changes(&before, after);
    assert_eq!(live.name, "B");
    assert!(live.audio.muted, "changed elsewhere meanwhile, must stay");
}

#[test]
fn a_project_file_leaves_its_secrets_behind() {
    let mut p = Project::blank();
    p.streams[0].key = "cle".into();
    p.srt[0].url = "srt://h:9000?mode=caller&passphrase=abc&latency=200".into();
    let url = "srt://h:1?passphrase=abc".to_string();
    p.inputs.push(Input::new(1, "N", Kind::Network { url, buffer_ms: 0 }));
    let p = p.without_secrets();
    assert_eq!(p.streams[0].key, "");
    assert_eq!(p.srt[0].url, "srt://h:9000?mode=caller&latency=200");
    assert_eq!(p.inputs[0].kind, Kind::Network { url: "srt://h:1".into(), buffer_ms: 0 });
}

#[test]
fn a_new_setting_is_not_a_new_source() {
    let video =
        |path: &str, rate| Kind::Video { path: path.into(), looped: false, mark_in: 0, mark_out: 0, rate };
    assert!(video("a", 1.0).same_source(&video("a", 2.0)));
    assert!(!video("a", 1.0).same_source(&video("b", 1.0)));
    assert!(!Kind::Bars.same_source(&Kind::Clock));
    // Another presentation starts at its first slide, not where the last one was.
    let deck = |path: &str| Kind::PowerPoint { path: path.into() };
    assert!(!deck("a.pptx").same_source(&deck("b.pptx")));
}

fn call(token: &str, turn_password: &str) -> Kind {
    Kind::VideoCall {
        token: token.into(),
        address: "studio.example".into(),
        stun: "stun:s:3478".into(),
        turn: "turn:t:3478".into(),
        turn_user: "u".into(),
        turn_password: turn_password.into(),
        return_sound: ReturnSound::Bus(2),
    }
}

#[test]
fn a_project_file_leaves_the_guest_link_behind() {
    let mut p = Project::blank();
    p.inputs.push(Input::new(1, "Invité", call("0123456789abcdef", "mdp")));
    let p = p.without_secrets();
    assert_eq!(p.inputs[0].kind, call("", ""), "the link and the TURN password stay on this computer");
}

#[test]
fn a_call_saved_with_fewer_settings_still_opens() {
    let json = r#"{"inputs":[{"id":1,"name":"Invité","kind":{"VideoCall":{"token":"ab"}}}]}"#;
    let p: Project = serde_json::from_str(json).unwrap();
    let Kind::VideoCall { token, return_sound, stun, .. } = &p.inputs[0].kind else { panic!() };
    assert_eq!((token.as_str(), *return_sound, stun.as_str()), ("ab", ReturnSound::MasterMinusGuest, ""));
}

#[test]
fn changing_what_a_guest_hears_keeps_them_connected() {
    let before = call("a", "p");
    let mut after = before.clone();
    if let Kind::VideoCall { return_sound, address, .. } = &mut after {
        *return_sound = ReturnSound::Off;
        address.clear();
    }
    assert!(!after.restarts_source(&before));
    assert!(call("b", "p").restarts_source(&before), "a new link drops the old guest");
    assert!(call("a", "q").restarts_source(&before), "new TURN settings need a new call");
    assert!(Kind::Clock.restarts_source(&Kind::Bars));
}

/// Later versions will add to sets too: what is missing takes its default.
#[test]
fn a_virtual_set_with_missing_fields_still_opens() {
    let kind: Kind = serde_json::from_str(r#"{"VirtualSet":{"cameras":[{"name":"Large"}]}}"#).unwrap();
    let Kind::VirtualSet { look, background, cameras, camera, .. } = kind else { panic!("{kind:?}") };
    assert_eq!((look, background, camera), (SetLook::Studio, None, 0));
    assert_eq!(cameras[0].view, SetView::default());
}

/// Nothing runs for a delay: a new source or time is followed at once, and
/// what it already holds keeps playing.
#[test]
fn a_video_delay_saved_without_its_settings_still_opens() {
    let kind: Kind = serde_json::from_str(r#"{"VideoDelay":{}}"#).unwrap();
    assert_eq!(kind, Kind::VideoDelay { source: None, ms: 0 });
    let a = Kind::VideoDelay { source: Some(1), ms: 500 };
    let b = Kind::VideoDelay { source: Some(2), ms: 900 };
    assert!(!b.restarts_source(&a));
    assert!(b.same_source(&a));
    assert!(b.restarts_source(&Kind::Scene));
}

/// A camera saved before it had a video mode opens in automatic, and a new
/// pick opens the device again.
#[test]
fn a_camera_saved_without_a_mode_opens_in_automatic() {
    let kind: Kind = serde_json::from_str(r#"{"Camera":{"device":"DeckLink","ptz_host":""}}"#).unwrap();
    let Kind::Camera { ref device, ref ptz_host, ref mode } = kind else { panic!("not a camera") };
    assert_eq!((device.as_str(), ptz_host.as_str(), mode.as_str()), ("DeckLink", "", ""));
    let picked: Kind =
        serde_json::from_str(r#"{"Camera":{"device":"DeckLink","ptz_host":"","mode":"1920x1080@25"}}"#)
            .unwrap();
    assert!(matches!(&picked, Kind::Camera { mode, .. } if mode == "1920x1080@25"));
    assert!(picked.restarts_source(&kind));
}
