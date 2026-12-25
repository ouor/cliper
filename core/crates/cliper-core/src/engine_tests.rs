//! Engine-level tests: project mutations, optimistic concurrency, job
//! bookkeeping, cleanup levels, migration of clip projects, IPC dispatch,
//! queue, alignment and audio windows. Tests that need ffmpeg or model files skip when those are
//! missing.

use super::*;
use crate::project::Origin;

fn temp_root(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("cliper-test-{tag}-{}-{}", std::process::id(), project::new_id("")));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn engine(tag: &str) -> (Arc<Engine>, tokio::sync::mpsc::UnboundedReceiver<Event>, PathBuf) {
    let root = temp_root(tag);
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let cfg = EngineConfig { projects_root: root.clone(), models_dir: root.join("models"), prefer_cpu: true, keep_awake: Some(false), prefs_path: None };
    (Engine::new(cfg, tx), rx, root)
}

fn song(start: f64, end: f64) -> Song {
    Song {
        id: String::new(),
        title: String::new(),
        artist: String::new(),
        start,
        end,
        origin: Origin::Auto,
        enabled: true,
        reviewed: false,
        note: String::new(),
        confidence: None,
        mutes: Vec::new(),
        mute_enabled: true,
        fade_in: None,
        fade_out: None,
        export: None,
        video_wanted: false,
        listened: false,
        detected: None,
        extra: Default::default(),
    }
}

fn mute(start: f64, end: f64, origin: Origin) -> Mute {
    Mute { id: String::new(), start, end, fade_in: 0.2, fade_out: 0.2, origin, confirmed: false, gain_db: None }
}

/// A project with two songs, saved through the store.
async fn project_with_songs(eng: &Arc<Engine>) -> Project {
    let mut p = eng.store.create("t1", "test").unwrap();
    eng.store.save(&mut p).unwrap();
    eng.set_songs("t1", vec![song(100.0, 300.0), song(1000.0, 1200.0)], None).await.unwrap()
}

fn ffmpeg_available() -> bool {
    std::process::Command::new(ffmpeg::ffmpeg_path()).arg("-version").output().is_ok_and(|o| o.status.success())
}

#[tokio::test]
async fn revision_conflict_and_partial_updates() {
    let (eng, _rx, root) = engine("rev");
    let p = project_with_songs(&eng).await;
    let rev = p.revision;
    let sid = p.songs[0].id.clone();

    let p2 = eng.update_song("t1", &sid, json!({ "title": "Melt", "fade_out": 2.5 }), Some(rev)).await.unwrap();
    assert_eq!(p2.songs[0].title, "Melt");
    assert_eq!(p2.songs[0].fade_out, Some(2.5));
    assert_eq!(p2.revision, rev + 1);
    // the old revision is now stale
    let e = eng.update_song("t1", &sid, json!({ "title": "x" }), Some(rev)).await.unwrap_err();
    assert_eq!(e.code, "CONFLICT");
    assert_eq!(eng.get("t1").unwrap().songs[0].title, "Melt");
    // protected fields
    assert_eq!(eng.update_song("t1", &sid, json!({ "clip_id": "c" }), None).await.unwrap_err().code, "INVALID_PARAMS");
    // bad range
    assert_eq!(eng.update_song("t1", &sid, json!({ "end": 50.0 }), None).await.unwrap_err().code, "INVALID_PARAMS");

    // mutes: add (manual → confirmed), replace, remove
    let (p3, mid) = eng.upsert_mute("t1", &sid, mute(110.0, 112.0, Origin::Manual), None).await.unwrap();
    let m = p3.songs[0].mutes.iter().find(|m| m.id == mid).unwrap();
    assert!(m.confirmed);
    let mut m2 = m.clone();
    m2.end = 113.0;
    let (p4, mid2) = eng.upsert_mute("t1", &sid, m2, None).await.unwrap();
    assert_eq!(mid, mid2);
    assert_eq!(p4.songs[0].mutes.len(), 1);
    assert_eq!(p4.songs[0].mutes[0].end, 113.0);
    assert_eq!(eng.remove_mute("t1", &sid, "nope", None).await.unwrap_err().code, "NOT_FOUND");
    let p5 = eng.remove_mute("t1", &sid, &mid, None).await.unwrap();
    assert!(p5.songs[0].mutes.is_empty());

    // add / remove songs; duplicate ids in songs.set are made unique
    let (p6, new_id) = eng.add_song("t1", song(2000.0, 2100.0), None).await.unwrap();
    assert!(p6.songs.iter().any(|s| s.id == new_id));
    let mut dup = p6.songs.clone();
    dup[1].id = dup[0].id.clone();
    let p7 = eng.set_songs("t1", dup, None).await.unwrap();
    let ids: std::collections::HashSet<_> = p7.songs.iter().map(|s| &s.id).collect();
    assert_eq!(ids.len(), p7.songs.len());
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn settings_are_validated() {
    let (eng, _rx, root) = engine("settings");
    project_with_songs(&eng).await;
    let s = Settings { mute_fade: -1.0, ..Default::default() };
    assert_eq!(eng.update_settings("t1", s).await.unwrap_err().code, "INVALID_PARAMS");
    let s = Settings { video_codec: "hevc_nvenc".into(), ..Default::default() };
    assert_eq!(eng.update_settings("t1", s).await.unwrap_err().code, "INVALID_PARAMS");
    let s = Settings { margin_before: 10.0, ..Default::default() };
    assert_eq!(eng.update_settings("t1", s).await.unwrap().settings.margin_before, 10.0);
    // path-like ids are rejected
    assert_eq!(eng.get("../t1").unwrap_err().code, "NOT_FOUND");
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn jobs_busy_conflicts_wait_and_panics() {
    let (eng, _rx, root) = engine("jobs");
    project_with_songs(&eng).await;
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let j1 = eng
        .spawn_job("audio.fetch", "t1", Vec::new(), move |_e, _c| async move {
            let _ = rx.await;
            Ok(json!({ "ok": 1 }))
        })
        .unwrap();
    // same kind, and a conflicting kind, are BUSY
    let busy = |r: ApiResult<String>| r.unwrap_err().code;
    assert_eq!(busy(eng.spawn_job("audio.fetch", "t1", Vec::new(), |_e, _c| async { Ok(json!(null)) })), "BUSY");
    assert_eq!(busy(eng.spawn_job("detect.run", "t1", Vec::new(), |_e, _c| async { Ok(json!(null)) })), "BUSY");
    // an unrelated kind is fine
    let j2 = eng.spawn_job("vod.check", "t1", Vec::new(), |_e, _c| async { Ok(json!(2)) }).unwrap();
    assert_eq!(eng.wait_job(&j2).await.unwrap(), json!(2));
    tx.send(()).unwrap();
    assert_eq!(eng.wait_job(&j1).await.unwrap(), json!({ "ok": 1 }));

    // a panicking job fails with INTERNAL and doesn't stay BUSY
    let j3 = eng.spawn_job("detect.run", "t1", Vec::new(), |_e, _c| async { panic!("boom") }).unwrap();
    let e = eng.wait_job(&j3).await.unwrap_err();
    assert_eq!(e.code, "INTERNAL");
    assert!(e.message.contains("boom"));
    let j4 = eng.spawn_job("detect.run", "t1", Vec::new(), |_e, _c| async { Ok(json!(4)) }).unwrap();
    assert_eq!(eng.wait_job(&j4).await.unwrap(), json!(4));
    // the failure was recorded on the project, and cleared by the success
    assert!(eng.get("t1").unwrap().last_error.is_none());
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn failed_job_is_recorded() {
    let (eng, _rx, root) = engine("lasterr");
    project_with_songs(&eng).await;
    let j = eng.spawn_job("clips.fetch", "t1", Vec::new(), |_e, _c| async { Err(ApiError::new("NETWORK", "offline")) }).unwrap();
    assert_eq!(eng.wait_job(&j).await.unwrap_err().code, "NETWORK");
    let le = eng.get("t1").unwrap().last_error.unwrap();
    assert_eq!((le.kind.as_str(), le.code.as_str()), ("clips.fetch", "NETWORK"));
    assert_eq!(eng.list()[0].last_error.as_ref().unwrap().code, "NETWORK");
    let _ = std::fs::remove_dir_all(root);
}

fn audio_state(file: &str, frames: Vec<u32>) -> project::AudioState {
    let n = frames.len();
    let dur = frames.iter().map(|&f| f as f64).sum::<f64>() * 1024.0 / 48000.0;
    project::AudioState {
        file: file.into(),
        variant: 0,
        duration: dur,
        index: crate::hls::audio_extract::SegIndex { first_segment: 0, frames, durations: vec![8.0; n], samples_per_frame: 1024, sample_rate: 48000 },
        fetched_bytes: 0,
        full_source_bytes: 0,
        fallback_segments: 0,
        elapsed_sec: 0.0,
        dropped: false,
        track: None,
        rendition: None,
    }
}

fn source_info(container: crate::source::Container) -> crate::source::SourceInfo {
    crate::source::SourceInfo {
        platform: crate::source::Platform::Chzzk,
        video_id: "x".into(),
        url: String::new(),
        title: String::new(),
        channel: String::new(),
        duration: 80.0,
        container,
        variants: vec![crate::hls::m3u8::Variant { width: 1920, height: 1080, bandwidth: 8_000_000, codecs: None, url: String::new() }],
        audio_variant: 0,
        catalog: Default::default(),
        notes: Vec::new(),
        notices: Vec::new(),
        audio_tracks: Vec::new(),
        fingerprint: None,
    }
}

fn fake_span(eng: &Arc<Engine>, pid: &str, id: &str, start: f64, secs: f64) -> project::StemSpan {
    let dir = eng.store.dir(pid).join(format!("stems/{id}"));
    std::fs::create_dir_all(&dir).unwrap();
    let frames = (secs * 48000.0) as u64;
    for f in ["orig.wav", "vocals.wav"] {
        wav::write_f32(&dir.join(f), 48000, 2, &vec![0.1; frames as usize * 2]).unwrap();
    }
    project::StemSpan {
        id: id.into(),
        start,
        end: start + secs,
        frames,
        sample_rate: 48000,
        dir: format!("stems/{id}"),
        model: "m".into(),
        device: runtime::Device::Cpu,
        version: project::STEM_VERSION,
        created_at: project::now(),
    }
}

#[tokio::test]
async fn cleanup_levels_keep_decisions_and_respect_pin() {
    let (eng, _rx, root) = engine("cleanup");
    let mut p = eng.store.create("t2", "test").unwrap();
    p.source = Some(source_info(crate::source::Container::Ts));
    // ten 8 s segments
    p.audio = Some(audio_state("audio.aac", vec![375; 10]));
    p.settings.margin_before = 0.0;
    p.settings.margin_after = 0.0;
    let mut s = song(20.0, 30.0);
    s.id = "s1".into();
    s.mutes.push(mute(21.0, 22.0, Origin::Manual));
    let mut off = song(60.0, 70.0);
    off.id = "s2".into();
    off.enabled = false;
    p.songs = vec![s, off];
    p.pinned = true;
    std::fs::write(eng.store.path("t2", "audio.aac"), vec![1u8; 1000]).unwrap();
    for i in 0..10 {
        let f = vstore::segment_path(&eng.store.dir("t2"), 0, i, crate::source::Container::Ts);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, vec![0x47u8; 188]).unwrap();
    }
    p.stems.push(fake_span(&eng, "t2", "st1", 16.0, 2.0));
    eng.store.save(&mut p).unwrap();

    let u = eng.storage_usage("t2").unwrap();
    assert_eq!((u.video, u.unused_video, u.audio), (1880, 188 * 8, 1000));
    assert_eq!(u.video_sec, 80.0);
    assert!(u.stems > 0 && u.pinned);

    // pinned: refused unless forced
    assert_eq!(eng.media_drop("t2", DropLevel::Unused, false).await.unwrap_err().code, "PINNED");
    let (_, freed) = eng.media_drop("t2", DropLevel::Unused, true).await.unwrap();
    assert_eq!(freed, 188 * 8);
    // segments 2 and 3 (16–32 s) hold the enabled song; the excluded one doesn't count
    let left: Vec<usize> = eng.with_ps("t2", |ps| ps.have.keys().copied().collect()).unwrap();
    assert_eq!(left, vec![2, 3]);
    assert_eq!(eng.video_state("t2").unwrap().have_sec, 16.0);

    eng.set_pinned("t2", false).await.unwrap();
    let (p, _) = eng.media_drop("t2", DropLevel::Stems, false).await.unwrap();
    assert!(p.stems.is_empty() && !eng.store.dir("t2").join("stems/st1").exists());
    assert_eq!(eng.video_state("t2").unwrap().have_sec, 16.0, "stems level keeps video");
    let (_, freed) = eng.media_drop("t2", DropLevel::Video, false).await.unwrap();
    assert_eq!(freed, 376);
    assert_eq!(eng.video_state("t2").unwrap().have_sec, 0.0);
    let (p, _) = eng.media_drop("t2", DropLevel::Audio, false).await.unwrap();
    assert!(p.audio.as_ref().unwrap().dropped && !eng.store.path("t2", "audio.aac").exists());
    // decisions stay
    assert_eq!(p.songs.len(), 2);
    assert_eq!(p.songs[0].mutes.len(), 1);
    assert!(eng.list()[0].pinned == Some(p.pinned) && !eng.list()[0].has_audio);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn video_requests_need_audio_and_respect_gone_vods() {
    let (eng, _rx, root) = engine("vreq");
    let mut p = eng.store.create("t3", "test").unwrap();
    eng.store.save(&mut p).unwrap();
    let r = crate::ipc::server::dispatch(&eng, "video.fetch", json!({ "id": "t3", "ranges": [[0.0, 10.0]] })).await;
    assert_eq!(r.unwrap_err().code, "PRECONDITION");
    p = eng.get("t3").unwrap();
    p.source = Some(source_info(crate::source::Container::Ts));
    p.audio = Some(audio_state("audio.aac", vec![375; 10]));
    p.vod = Some(project::VodStatus { status: project::VodState::Gone, checked_at: project::now(), code: None });
    eng.store.save(&mut p).unwrap();
    eng.reload_ps("t3").unwrap();
    // estimate works offline: 0–10 s widened by the edge margin → 2 segments
    let e = eng.video_estimate("t3", &FetchArgs { ranges: Some(vec![(0.0, 10.0)]), ..Default::default() }).unwrap();
    assert_eq!((e.total_sec, e.missing_sec), (16.0, 16.0));
    assert_eq!(e.estimated_bytes, 16_000_000);
    assert_eq!(eng.video_fetch("t3", FetchArgs { ranges: Some(vec![(0.0, 10.0)]), ..Default::default() }).unwrap_err().code, "VOD_GONE");
    let r = crate::ipc::server::dispatch(&eng, "video.status", json!({ "id": "t3" })).await.unwrap();
    assert_eq!(r["ranges"], json!([]));
    let n = crate::ipc::server::dispatch(&eng, "system.net_stats", serde_json::Value::Null).await.unwrap();
    assert_eq!(n["limit"], json!(4));
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn clip_projects_are_adopted_without_downloading() {
    let (eng, _rx, root) = engine("migrate");
    let dir = root.join("old1");
    std::fs::create_dir_all(dir.join("clips/c1")).unwrap();
    std::fs::write(dir.join("clips/c1/source.mp4"), vec![0u8; 3000]).unwrap();
    for f in ["orig.wav", "vocals.wav"] {
        wav::write_f32(&dir.join("clips/c1").join(f), 48000, 2, &vec![0.0; 48000 * 2 * 3]).unwrap();
    }
    let mut p = Project::new("old1", "x");
    p.source = Some(source_info(crate::source::Container::Fmp4));
    p.audio = Some(audio_state("audio.aac", vec![375; 10]));
    let mut s = song(17.0, 19.0);
    s.id = "s1".into();
    p.songs.push(s);
    // the @1 file: clips, clip_id, and a field this engine doesn't know
    let mut v = serde_json::to_value(&p).unwrap();
    v["schema"] = json!("cliper/project@1");
    v.as_object_mut().unwrap().remove("uid");
    v["songs"][0]["clip_id"] = json!("c1");
    v["songs"][0]["future_song_field"] = json!(7);
    v["future_field"] = json!({ "keep": true });
    v["clips"] = json!([{
        "id": "c1", "start": 15.0, "end": 21.0,
        "video": { "path": "C:/somewhere/else/source.mp4", "variant": 0, "resolution": "1920x1080",
                   "segments": { "first": 1, "last": 3, "seg_start": 8.0, "trim": 0.0 },
                   "vod_start": 8.0, "duration": 16.0, "bytes": 3000, "skipped_variants": [] },
        "offset": 0.0123,
        "stems": { "orig": "C:/somewhere/else/orig.wav", "vocals": "C:/somewhere/else/vocals.wav", "sample_rate": 48000,
                   "frames": 144000, "model": "m", "device": "cuda", "elapsed_sec": 1.0 },
        "talk": [[17.5, 18.0]], "song_ids": ["s1"], "pinned": false, "alignment": null
    }]);
    let original = serde_json::to_vec(&v).unwrap();
    std::fs::write(dir.join("project.json"), &original).unwrap();

    let q = eng.get("old1").unwrap();
    assert_eq!(q.schema, project::SCHEMA);
    assert!(!q.uid.is_empty());
    assert_eq!(q.stems.len(), 1);
    let sp = &q.stems[0];
    assert_eq!(sp.dir, "clips/c1");
    assert_eq!(sp.version, 0, "adopted spans are checked again");
    assert_eq!((sp.start * 48000.0).round() as i64, ((8.0123f64) * 48000.0).round() as i64);
    assert_eq!(sp.frames, 48000 * 3);
    assert_eq!(q.talk, vec![(17.5, 18.0)]);
    assert_eq!(q.talk_scanned, vec![(8.0123, 24.0123)]);
    // A-2: the original is kept, unknown fields survive, protocol-2 leftovers go
    assert_eq!(std::fs::read(dir.join("project.json.bak-@1")).unwrap(), original);
    let saved: Value = serde_json::from_slice(&std::fs::read(dir.join("project.json")).unwrap()).unwrap();
    assert_eq!(saved["future_field"], json!({ "keep": true }));
    assert_eq!(saved["songs"][0]["future_song_field"], json!(7));
    assert!(saved.get("clips").is_none() && saved["songs"][0].get("clip_id").is_none());
    // the clip's two segments count as video on disk; nothing is queued
    let st = eng.video_state("old1").unwrap();
    assert_eq!(st.have_sec, 16.0);
    assert!(st.requests.is_empty());
    assert_eq!(st.ranges[0].height, Some(1080));
    // saved: loading again doesn't migrate twice
    let idx = vstore::VideoIndex::load(&dir).unwrap();
    assert_eq!(idx.legacy.len(), 1);
    assert_eq!((idx.legacy[0].first, idx.legacy[0].last, idx.legacy[0].file.as_str()), (1, 3, "clips/c1/source.mp4"));
    let uid = q.uid.clone();
    eng.forget_ps("old1");
    let q = eng.get("old1").unwrap();
    assert_eq!(q.uid, uid, "the uid is stable");
    assert_eq!(vstore::VideoIndex::load(&dir).unwrap().legacy.len(), 1);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn newer_schemas_are_refused_and_left_alone() {
    // A-2: a project written by a newer Cliper is not "migrated" down
    let (eng, _rx, root) = engine("newer");
    let dir = root.join("new1");
    std::fs::create_dir_all(&dir).unwrap();
    let mut v = serde_json::to_value(Project::new("new1", "x")).unwrap();
    v["schema"] = json!("cliper/project@99");
    v["something_new"] = json!(1);
    let bytes = serde_json::to_vec(&v).unwrap();
    std::fs::write(dir.join("project.json"), &bytes).unwrap();
    assert_eq!(eng.get("new1").unwrap_err().code, "SCHEMA_NEWER");
    assert_eq!(std::fs::read(dir.join("project.json")).unwrap(), bytes, "untouched");
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_corrupt_video_index_is_set_aside_not_reset() {
    // A-3: index.json that doesn't parse: kept as index.json.corrupt-*, the
    // last good copy (.bak) is used, and the state reports it
    let (eng, _rx, root) = engine("corrupt");
    let mut p = eng.store.create("c1", "x").unwrap();
    p.source = Some(source_info(crate::source::Container::Fmp4));
    p.audio = Some(audio_state("audio.aac", vec![375; 10]));
    eng.store.save(&mut p).unwrap();
    let dir = eng.store.dir("c1");
    let idx = vstore::VideoIndex { pending_process: vec![(1.0, 2.0)], ..Default::default() };
    idx.save(&dir).unwrap();
    idx.save(&dir).unwrap(); // a .bak exists
    let f = dir.join(vstore::DIR).join("index.json");
    std::fs::write(&f, b"{ truncated").unwrap();
    let st = eng.video_state("c1").unwrap();
    assert_eq!(st.warnings.len(), 1, "{:?}", st.warnings);
    let names: Vec<String> = std::fs::read_dir(dir.join(vstore::DIR)).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    assert!(names.iter().any(|n| n.starts_with("index.json.corrupt-")), "{names:?}");
    assert_eq!(eng.with_ps("c1", |ps| ps.idx.pending_process.clone()).unwrap(), vec![(1.0, 2.0)]);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn ipc_dispatch_shapes() {
    let (eng, _rx, root) = engine("ipc");
    let p = project_with_songs(&eng).await;
    let sid = p.songs[0].id.clone();
    let r = crate::ipc::server::dispatch(&eng, "song.update", json!({ "id": "t1", "song_id": sid, "patch": { "reviewed": true } })).await.unwrap();
    assert_eq!(r["songs"][0]["reviewed"], json!(true));
    let r = crate::ipc::server::dispatch(&eng, "mute.upsert", json!({ "id": "t1", "song_id": sid, "mute": serde_json::to_value(mute(101.0, 102.0, Origin::Auto)).unwrap() }))
        .await
        .unwrap();
    assert!(r["mute_id"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(r["project"]["songs"][0]["mutes"][0]["confirmed"], json!(false));
    assert_eq!(crate::ipc::server::dispatch(&eng, "nope", json!({})).await.unwrap_err().code, "METHOD_NOT_FOUND");
    // protocol 4: the protocol-2 leftovers are gone (A-8)
    for m in ["clips.plan", "clips.fetch", "clip.drop_media", "clip.extend", "project.drop_media"] {
        assert_eq!(crate::ipc::server::dispatch(&eng, m, json!({ "id": "t1" })).await.unwrap_err().code, "METHOD_NOT_FOUND", "{m}");
    }
    assert_eq!(crate::ipc::server::dispatch(&eng, "song.update", json!({ "id": "t1" })).await.unwrap_err().code, "INVALID_PARAMS");
    let n = crate::ipc::server::event_to_notification(Event::JobStarted { job_id: "j".into(), kind: "k".into(), project_id: "p".into(), items: vec!["a".into()] });
    assert_eq!(n["method"], "job.started");
    assert!(n["params"].get("event").is_none());
    assert_eq!(n["params"]["items"], json!(["a"]));
    let n = crate::ipc::server::event_to_notification(Event::VideoRequestDone {
        project_id: "p".into(),
        request_id: "r".into(),
        status: "done".into(),
        failed: vec![],
        code: None,
    });
    assert_eq!(n["method"], "video.request_done");
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn queue_reports_failures_and_cancels() {
    let (eng, _rx, root) = engine("queue");
    let added = eng.queue_add(vec!["definitely not a vod".into(), "also not".into()], crate::queue::QueueThrough::Detect, None, None);
    assert_eq!(added.len(), 2);
    eng.queue_cancel(&added[1].id);
    for _ in 0..100 {
        let q = eng.queue();
        if q.iter().all(|e| e.status != crate::queue::QueueStatus::Waiting && e.status != crate::queue::QueueStatus::Running) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let q = eng.queue();
    assert_eq!(q[0].status, crate::queue::QueueStatus::Failed);
    assert_eq!(q[0].error.as_ref().unwrap().code, "UNRECOGNIZED_INPUT");
    assert_eq!(q[1].status, crate::queue::QueueStatus::Cancelled);
    let _ = std::fs::remove_dir_all(root);
}

/// Noise-like test signal (deterministic), interleaved stereo.
fn noise(seconds: f64, rate: u32) -> Vec<f32> {
    let mut x = 0x1234_5678u32;
    (0..(seconds * rate as f64) as usize * 2)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            (x as f32 / u32::MAX as f32 - 0.5) * 0.5
        })
        .collect()
}

fn encode(src_wav: &Path, out: &Path, args: &[&str]) {
    let mut c = ffmpeg::command();
    c.arg("-y").arg("-i").arg(src_wav).args(args).arg(out);
    ffmpeg::run(c).unwrap();
}

#[tokio::test]
async fn audio_window_is_sample_exact_on_adts() {
    if !ffmpeg_available() {
        return;
    }
    let (eng, _rx, root) = engine("window");
    let mut p = eng.store.create("w1", "test").unwrap();
    let wavp = root.join("src.wav");
    wav::write_f32(&wavp, 48000, 2, &noise(30.0, 48000)).unwrap();
    let aac = eng.store.path("w1", "audio.aac");
    // no perceptual noise substitution: PNS bands are filled from the decoder's
    // random generator, so they can't be bit-identical when decoding starts
    // mid-stream (streams' encoders rarely use PNS; on the real chzzk audio the
    // window is bit-identical)
    encode(&wavp, &aac, &["-c:a", "aac", "-aac_pns", "0", "-b:a", "160k", "-f", "adts"]);
    let frames = adts_index(&aac).unwrap().len() as u32;
    p.source = Some(crate::source::SourceInfo {
        platform: crate::source::Platform::Chzzk,
        video_id: "w1".into(),
        url: String::new(),
        title: String::new(),
        channel: String::new(),
        duration: 30.0,
        container: crate::source::Container::Ts,
        variants: Vec::new(),
        audio_variant: 0,
        catalog: Default::default(),
        notes: Vec::new(),
        notices: Vec::new(),
        audio_tracks: Vec::new(),
        fingerprint: None,
    });
    p.audio = Some(project::AudioState {
        file: "audio.aac".into(),
        variant: 0,
        duration: frames as f64 * 1024.0 / 48000.0,
        index: crate::hls::audio_extract::SegIndex { first_segment: 0, frames: vec![frames], durations: vec![30.0], samples_per_frame: 1024, sample_rate: 48000 },
        fetched_bytes: 0,
        full_source_bytes: 0,
        fallback_segments: 0,
        elapsed_sec: 0.0,
        dropped: false,
        track: None,
        rendition: None,
    });
    eng.store.save(&mut p).unwrap();
    let full = ffmpeg::decode(&aac, 48000, 2, None, None).unwrap().read_all().unwrap();
    for start in [0.0, 3.21, 17.0] {
        let r = eng.audio_window("w1", start, 2.0, None, None).await.unwrap();
        let w = wav::read_f32(Path::new(r["path"].as_str().unwrap())).unwrap();
        let a = (start * 48000.0).round() as usize * 2;
        assert_eq!(w.samples.len(), 2 * 96000);
        let diff = w.samples.iter().zip(&full[a..]).map(|(x, y)| (x - y).abs()).fold(0f32, f32::max);
        assert!(diff < 1e-6, "window at {start}: max diff {diff}");
    }
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn alignment_measures_known_offset_and_flags_silence() {
    if !ffmpeg_available() {
        return;
    }
    let (_eng, _rx, root) = engine("align");
    let rec = root.join("rec.wav");
    let sig = noise(90.0, 48000);
    wav::write_f32(&rec, 48000, 2, &sig).unwrap();
    // a stretch whose media t = 0 is VOD 20.5 (so m = −20.5), predicted as −20.0
    let clip = root.join("clip.mka");
    let mut c = ffmpeg::command();
    c.arg("-y").args(["-ss", "20.5"]).arg("-i").arg(&rec).args(["-t", "60", "-c:a", "flac"]).arg(&clip);
    ffmpeg::run(c).unwrap();
    let analysis = |s: f64, d: f64| -> ApiResult<Vec<f32>> { Ok(ffmpeg::decode(&rec, 8000, 1, Some(s), Some(d))?.read_all()?) };
    let pieces = [crate::video::media::Piece::Local { file: clip.clone(), track: 0 }];
    let a = video_impl::measure_m(&root, crate::source::Container::Fmp4, &pieces, 0.0, -20.0, 0, analysis);
    assert!(a.ok && a.method == "measured", "{} {}", a.method, a.corr);
    assert!((a.m + 20.5).abs() < 0.002, "m {}", a.m);

    // silent stretch: not confirmed, falls back to the prediction (not a fake match)
    let silent = root.join("silent.wav");
    wav::write_f32(&silent, 48000, 2, &vec![0.0; 48000 * 2 * 60]).unwrap();
    let pieces = [crate::video::media::Piece::Local { file: silent, track: 0 }];
    let a = video_impl::measure_m(&root, crate::source::Container::Fmp4, &pieces, 0.0, -20.0, 0, analysis);
    assert!(!a.ok && a.method == "predicted" && a.m == -20.0);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn probs_from_truncated_bytes_is_none() {
    let p = Probs { fps: 10.0, duration: 1.0, music: vec![0.1; 10], speech: vec![0.2; 10], sing: vec![0.3; 10] };
    let b = p.to_bytes();
    assert!(Probs::from_bytes(&b).is_some());
    assert!(Probs::from_bytes(&b[..b.len() - 5]).is_none());
    assert!(Probs::from_bytes(&b[..10]).is_none());
}

#[test]
fn resample_grid_matches_linear_interpolation() {
    // 11 frames over 1 s → 10 output frames at 10 fps, a straight ramp
    let frames: Vec<[f32; 3]> = (0..11).map(|i| [i as f32 / 10.0, 0.0, 1.0]).collect();
    let p = panns::resample_grid(&frames, 1.0);
    assert_eq!(p.music.len(), 10);
    for (i, v) in p.music.iter().enumerate() {
        assert!((v - i as f32 / 10.0).abs() < 1e-6);
    }
    assert!(panns::resample_grid(&[], 1.0).music.iter().all(|&v| v == 0.0));
    assert_eq!(panns::resample_grid(&[[0.5, 0.5, 0.5]], 0.5).music, vec![0.5; 5]);
}

#[test]
fn parsers_survive_garbage() {
    let mut x = 0x9e37_79b9u32;
    for len in [0usize, 7, 8, 16, 188, 376, 1000, 4096] {
        for _ in 0..200 {
            let mut b: Vec<u8> = (0..len)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    x as u8
                })
                .collect();
            // sprinkle plausible headers
            if len >= 8 {
                b[4..8].copy_from_slice(b"moof");
                b[0] = 0x47;
            }
            let _ = crate::hls::mp4::iter_boxes(&b, 0, b.len());
            let _ = crate::hls::mp4::iter_segment_runs(&b);
            let _ = crate::hls::ts::extract_audio(&b);
        }
    }
}

#[test]
fn cookies_roundtrip_and_migrate() {
    let root = temp_root("cookies");
    // an older plaintext file is read (and migrated on Windows)
    std::fs::write(root.join("cookies.json"), br#"{"NID_AUT":"a","NID_SES":"b","AuthTicket":"c"}"#).unwrap();
    let jar = CookieJar::load(&root);
    assert_eq!(jar.get().unwrap().len(), 3);
    let st = jar.status();
    assert_eq!(st.platforms, vec!["chzzk".to_string(), "soop".to_string()]);
    if cfg!(windows) {
        assert!(st.encrypted && !root.join("cookies.json").exists());
        assert_eq!(CookieJar::load(&root).get().unwrap()["NID_SES"], "b");
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn separator_streams_like_whole_and_keeps_length() {
    let models = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../models");
    let spec = ModelSpec::voc_ft();
    if !models.join(&spec.file).is_file() {
        return;
    }
    let mut sep = crate::ml::separator::Separator::open(&models, spec.clone(), true).unwrap();
    let gen_len = spec.gen_size();
    let mix = noise(gen_len as f64 * 2.0 / 44100.0 + 0.3, 44100);
    let noop = crate::progress::noop();
    let c = CancellationToken::new();
    let whole = sep.separate(&mix, &noop, &c).unwrap();
    assert_eq!(whole.len(), mix.len());
    // the same through odd-sized reads
    let (mut pos, mut out) = (0usize, Vec::new());
    sep.separate_stream(
        &mut |b: &mut [f32]| {
            let n = b.len().min(2 * 777).min(mix.len() - pos);
            b[..n].copy_from_slice(&mix[pos..pos + n]);
            pos += n;
            Ok(n)
        },
        &mut |x: &[f32]| {
            out.extend_from_slice(x);
            Ok(())
        },
        None,
        &noop,
        &c,
    )
    .unwrap();
    assert_eq!(out, whole);
    // exact multiple of the hop length keeps its length too
    let exact = &mix[..gen_len * 2];
    assert_eq!(sep.separate(exact, &noop, &c).unwrap().len(), exact.len());
}

#[tokio::test]
async fn projects_from_other_locations_stay_listed() {
    let (eng, _rx, root) = engine("locations");
    let other = temp_root("locations-old");
    let single = temp_root("locations-single");
    // an old projects folder with one project, and a project folder moved elsewhere
    let old = Store::new(&other);
    let mut a = old.create("old1", "x").unwrap();
    old.save(&mut a).unwrap();
    let s = Store::new(&single);
    let mut b = s.create("moved1", "y").unwrap();
    s.save(&mut b).unwrap();
    let mut here = eng.store.create("here1", "z").unwrap();
    eng.store.save(&mut here).unwrap();

    let r = eng.add_root(&other).unwrap();
    assert_eq!(r["projects"].as_array().unwrap().len(), 1);
    let p = eng.open_project_at(&single.join("moved1")).await.unwrap();
    assert_eq!(p.id, "moved1");
    let ids = |e: &Arc<Engine>| {
        let mut v: Vec<String> = e.list().into_iter().map(|s| s.id).collect();
        v.sort();
        v
    };
    assert_eq!(ids(&eng), vec!["here1", "moved1", "old1"]);
    let moved = eng.list().into_iter().find(|s| s.id == "moved1").unwrap();
    assert!(moved.dir.unwrap().ends_with("moved1"));
    // C2-5: the loaded project says which folder it is, without storing it
    let mp = eng.get("moved1").unwrap();
    assert!(mp.dir.is_absolute() && mp.dir.ends_with("moved1"), "{:?}", mp.dir);
    eng.set_pinned("moved1", false).await.unwrap();
    let raw: Value = serde_json::from_slice(&std::fs::read(single.join("moved1/project.json")).unwrap()).unwrap();
    assert!(raw.get("dir").is_none());
    // works like any project: edits land in its own folder
    eng.set_pinned("old1", true).await.unwrap();
    assert!(Store::new(&other).load("old1").unwrap().pinned);
    // the same id from yet another place is refused
    let dup = temp_root("locations-dup");
    let d = Store::new(&dup);
    let mut c = d.create("moved1", "w").unwrap();
    d.save(&mut c).unwrap();
    assert_eq!(eng.open_project_at(&dup.join("moved1")).await.unwrap_err().code, "DUPLICATE_PROJECT");
    // remembered across restarts
    drop(eng);
    let (tx, _rx2) = tokio::sync::mpsc::unbounded_channel();
    let cfg = EngineConfig { projects_root: root.clone(), models_dir: root.join("models"), prefer_cpu: true, keep_awake: Some(false), prefs_path: None };
    let eng = Engine::new(cfg, tx);
    assert_eq!(ids(&eng), vec!["here1", "moved1", "old1"]);
    assert!(eng.remove_location(&other).unwrap());
    assert_eq!(ids(&eng), vec!["here1", "moved1"]);
    assert!(other.join("old1/project.json").is_file(), "nothing is deleted");
    for d in [root, other, single, dup] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_atomic_writes_of_one_file_all_succeed() {
    // QA-1: four segment downloads of a new rendition wrote init.mp4 through
    // one shared temp name; all but the first rename failed with "not found"
    let root = temp_root("atomic");
    let target = root.join("init.mp4");
    for round in 0..20 {
        let tasks: Vec<_> = (0..8u8)
            .map(|k| {
                let t = target.clone();
                tokio::spawn(async move { video_impl::write_atomic_blocking(t, vec![k; 4096 + round]).await })
            })
            .collect();
        for t in tasks {
            t.await.unwrap().unwrap();
        }
        assert_eq!(std::fs::metadata(&target).unwrap().len(), 4096 + round as u64);
    }
    let leftovers: Vec<_> = std::fs::read_dir(&root).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".part")).collect();
    assert!(leftovers.is_empty());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn models_stay_loaded_for_a_minute_after_the_last_job() {
    // QA-14: idle since an old check, but a short job just ended → keep
    let t0 = Instant::now();
    let idle_since = t0;
    let job_end = t0 + Duration::from_secs(50);
    assert!(!idle_long_enough(idle_since, job_end, t0 + Duration::from_secs(70)));
    assert!(idle_long_enough(idle_since, job_end, t0 + Duration::from_secs(110)));
    assert!(idle_long_enough(idle_since, t0, t0 + MODEL_IDLE));
}

#[tokio::test]
async fn switching_projects_folder_keeps_projects_opened_from_elsewhere() {
    // QA-6: folder A remembered a project opened from elsewhere; after the
    // switch to B, adding A brings that one along
    let (a, _rx, root_a) = engine("switch-a");
    let single = temp_root("switch-single");
    let s = Store::new(&single);
    let mut x = s.create("away1", "x").unwrap();
    s.save(&mut x).unwrap();
    a.open_project_at(&single.join("away1")).await.unwrap();
    let mut here = a.store.create("in_a", "y").unwrap();
    a.store.save(&mut here).unwrap();
    drop(a);
    let (b, _rx2, root_b) = engine("switch-b");
    let r = b.add_root(&root_a).unwrap();
    let mut ids: Vec<String> = r["projects"].as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap().to_string()).collect();
    ids.sort();
    assert_eq!(ids, vec!["away1", "in_a"]);
    for d in [root_a, root_b, single] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn export_records_follow_a_moved_project() {
    // QA-17
    let root = temp_root("relink");
    let st = Store::new(&root);
    let mut p = st.create("m1", "x").unwrap();
    let mut s = song(1.0, 2.0);
    s.export = Some(project::ExportInfo { path: "C:/somewhere/old/m1/exports/a_01.mp4".into(), exported_at: String::new(), duration: 1.0 });
    p.songs.push(s);
    st.save(&mut p).unwrap();
    std::fs::create_dir_all(root.join("m1/exports")).unwrap();
    std::fs::write(root.join("m1/exports/a_01.mp4"), b"x").unwrap();
    let q = st.load("m1").unwrap();
    assert_eq!(Path::new(&q.songs[0].export.as_ref().unwrap().path), root.join("m1").join("exports").join("a_01.mp4"));
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn refetching_cleaned_audio_keeps_the_detection() {
    // C2-4: "소리까지" cleanup, then audio.fetch: same audio → probs.bin,
    // detection and songs stay
    if !ffmpeg_available() {
        return;
    }
    let (eng, _rx, root) = engine("refetch");
    let rec = root.join("rec.wav");
    wav::write_f32(&rec, 48000, 2, &noise(20.0, 48000)).unwrap();
    let p = eng.create(&rec.to_string_lossy()).await.unwrap();
    let id = p.id.clone();
    eng.wait_job(&eng.job_fetch_audio(&id).unwrap()).await.unwrap();
    std::fs::write(eng.store.path(&id, "probs.bin"), Probs { fps: 10.0, duration: 20.0, music: vec![0.5; 200], speech: vec![0.1; 200], sing: vec![0.2; 200] }.to_bytes()).unwrap();
    eng.mutate(&id, |p| {
        p.detection = Some(Detection { probs_file: "probs.bin".into(), params: Params::default(), segments: vec![(2.0, 9.0)], candidates: vec![], device: runtime::Device::Cpu });
        Ok(())
    })
    .await
    .unwrap();
    eng.add_song(&id, song(2.0, 9.0), None).await.unwrap();
    let (p, _) = eng.media_drop(&id, DropLevel::Audio, false).await.unwrap();
    assert!(p.audio.as_ref().unwrap().dropped);
    eng.wait_job(&eng.job_fetch_audio(&id).unwrap()).await.unwrap();
    let q = eng.get(&id).unwrap();
    assert!(!q.audio.as_ref().unwrap().dropped);
    assert!(q.detection.is_some(), "detection kept");
    assert!(eng.store.path(&id, "probs.bin").is_file(), "probs.bin kept");
    assert_eq!(q.songs.len(), 1);
    assert_eq!((q.songs[0].start, q.songs[0].end), (2.0, 9.0));
    // an ordinary re-fetch (audio not dropped) still starts over
    eng.wait_job(&eng.job_fetch_audio(&id).unwrap()).await.unwrap();
    assert!(eng.get(&id).unwrap().detection.is_none() && !eng.store.path(&id, "probs.bin").exists());
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn the_queue_survives_a_restart() {
    // JB-11: what was waiting or running goes on after an engine restart
    let (eng, _rx, root) = engine("queue-restart");
    eng.queue_resume();
    eng.queue.lk().push(crate::queue::QueueEntry {
        id: "q1".into(),
        input: "not a vod".into(),
        through: crate::queue::QueueThrough::Detect,
        status: crate::queue::QueueStatus::Running,
        project_id: None,
        step: Some("audio.fetch".into()),
        job_id: Some("j".into()),
        error: None,
        added_at: String::new(),
        finished_at: None,
        settings: Some(json!({ "margin_before": 3.0 })),
        params: None,
    });
    eng.queue_cancel("nope");
    eng.queue_clear(); // writes the file, keeps the running entry
    let (tx, _rx2) = tokio::sync::mpsc::unbounded_channel();
    let again = Engine::new(EngineConfig { projects_root: root.clone(), models_dir: root.join("models"), prefer_cpu: true, keep_awake: Some(false), prefs_path: None }, tx);
    assert!(again.queue().is_empty(), "not before queue_resume");
    again.queue_resume();
    let q = again.queue();
    assert_eq!((q.len(), q[0].job_id.clone(), q[0].settings.is_some()), (1, None, true));
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn moved_edges_survive_a_new_detection() {
    // JA-01: only the edges were changed, nothing else
    let mut p = Project::new("t", "x");
    let run = |p: &mut Project, segs: Vec<(f64, f64)>| {
        let a = detect::Analysis { segments: segs.clone(), ..Default::default() };
        p.apply_detection(&a, Detection { probs_file: String::new(), params: Params::default(), segments: segs, candidates: vec![], device: runtime::Device::Cpu });
    };
    run(&mut p, vec![(10.0, 100.0), (200.0, 300.0)]);
    p.songs[0].start = 15.0;
    run(&mut p, vec![(12.0, 101.0), (205.0, 301.0)]);
    let got: Vec<_> = p.songs.iter().map(|s| (s.start, s.end)).collect();
    assert_eq!(got, vec![(15.0, 100.0), (205.0, 301.0)]);
    // a project from before `detected` was recorded
    p.songs.iter_mut().for_each(|s| s.detected = None);
    p.songs[1].end = 290.0;
    run(&mut p, vec![(12.0, 101.0), (206.0, 302.0)]);
    let got: Vec<_> = p.songs.iter().map(|s| (s.start, s.end)).collect();
    assert_eq!(got, vec![(15.0, 100.0), (205.0, 290.0)]);
}

#[tokio::test]
async fn deleting_keeps_exports_and_copies_stay_apart() {
    let (eng, _rx, root) = engine("delete");
    let p = project_with_songs(&eng).await;
    // D-01: a copy of an old-schema project under another folder name
    let (a, b) = (root.join("t1"), root.join("t1_old"));
    std::fs::create_dir_all(&b).unwrap();
    let mut v: Value = serde_json::from_slice(&std::fs::read(a.join("project.json")).unwrap()).unwrap();
    v["schema"] = json!("cliper/project@2");
    v["songs"] = json!([]);
    std::fs::write(b.join("project.json"), v.to_string()).unwrap();
    let ids: std::collections::BTreeSet<String> = eng.store.list().into_iter().map(|p| p.id).collect();
    assert_eq!(ids, ["t1".to_string(), "t1_old".to_string()].into());
    assert_eq!(eng.get("t1").unwrap().songs.len(), p.songs.len(), "the original is untouched");
    // JB-1: exported files stay
    std::fs::create_dir_all(a.join("exports")).unwrap();
    std::fs::write(a.join("exports/song.mp4"), b"x").unwrap();
    std::fs::write(a.join("audio.aac"), b"x").unwrap();
    eng.delete("t1").await.unwrap();
    assert!(a.join("exports/song.mp4").is_file() && !a.join("audio.aac").exists() && !eng.store.exists("t1"));
    eng.delete("t1_old").await.unwrap();
    assert!(!b.exists());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn unsafe_paths_are_ignored() {
    for (p, ok) in [("stems/a", true), ("audio.aac", true), ("../x", false), ("stems/../../x", false), ("C:/x", false), ("C:x", false), ("/x", false), ("", false)] {
        assert_eq!(project::store::is_inside(p), ok, "{p}");
    }
}

#[test]
fn cookies_of_two_platforms_are_kept_and_sent_apart() {
    let root = temp_root("cookies2");
    let map = |k: &str| Some(BTreeMap::from([(k.to_string(), "v".to_string())]));
    let mut jar = CookieJar::load(&root);
    jar.set(map("NID_AUT")).unwrap();
    jar.set(map("AuthTicket")).unwrap();
    let all = jar.get().unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(crate::cookies::for_platform(&all, "soop").keys().collect::<Vec<_>>(), vec!["AuthTicket"]);
    assert_eq!(crate::cookies::for_platform(&all, "chzzk").keys().collect::<Vec<_>>(), vec!["NID_AUT"]);
    jar.set(None).unwrap();
    assert!(CookieJar::load(&root).get().is_none());
    let _ = std::fs::remove_dir_all(root);
}

/// C-4: the broadcast's audio and playlist end a few ms apart; such a sliver is
/// silence, a real hole is an error.
#[tokio::test]
async fn slivers_at_the_ends_are_silence() {
    let (eng, _rx, root) = engine("edges");
    let mut p = eng.store.create("e1", "test").unwrap();
    p.source = Some(source_info(crate::source::Container::Ts));
    p.audio = Some(audio_state("audio.aac", vec![375; 10]));
    p.stems.push(fake_span(&eng, "e1", "a", 0.02, 79.94));
    eng.store.save(&mut p).unwrap();
    let p = eng.get("e1").unwrap();
    let (o, v) = eng.read_stems(&p, 0.0, 80.0).unwrap();
    assert_eq!((o.len(), v.len()), (80 * 48000 * 2, 80 * 48000 * 2));
    assert_eq!((o[0], o[48000 * 2]), (0.0, 0.1));
    // written in pieces: the same
    let (a, b) = (root.join("o.wav"), root.join("v.wav"));
    eng.write_stems(&p, 0.0, 80.0, &a, &b, &CancellationToken::new()).unwrap();
    assert_eq!(wav::read_f32(&a).unwrap().samples, o);
    let mut p2 = p.clone();
    p2.stems[0].end = 70.0;
    assert_eq!(eng.read_stems(&p2, 0.0, 80.0).unwrap_err().code, "PRECONDITION");
    let _ = std::fs::remove_dir_all(&root);
}

/// E-19: video that doesn't play is taken away only when it can be fetched again.
#[tokio::test]
async fn refetching_replaces_only_the_video_around_a_point() {
    let (eng, _rx, root) = engine("refetch");
    let mut p = eng.store.create("r1", "test").unwrap();
    p.source = Some(source_info(crate::source::Container::Ts));
    p.audio = Some(audio_state("audio.aac", vec![375; 10]));
    eng.store.save(&mut p).unwrap();
    let dir = eng.store.dir("r1");
    let seg = |i: usize| vstore::segment_path(&dir, 0, i, crate::source::Container::Ts);
    std::fs::create_dir_all(seg(0).parent().unwrap()).unwrap();
    for i in 0..10 {
        std::fs::write(seg(i), b"x").unwrap();
    }
    let _ = eng.video_state("r1").unwrap();
    eng.with_ps("r1", |ps| ps.vod_gone = true).unwrap();
    assert_eq!(eng.drop_segments_at("r1", 40.0).unwrap_err().code, "VOD_GONE");
    assert!((0..10).all(|i| seg(i).is_file()));
    eng.with_ps("r1", |ps| ps.vod_gone = false).unwrap();
    // segments of 8 s: 30–50 s touches 3, 4, 5, 6
    let r = eng.drop_segments_at("r1", 40.0).unwrap();
    assert_eq!((0..10).filter(|&i| !seg(i).is_file()).collect::<Vec<_>>(), vec![3, 4, 5, 6]);
    assert!((r[0].0 - 24.0).abs() < 0.5 && (r[0].1 - 56.0).abs() < 0.5, "{r:?}");
    let _ = std::fs::remove_dir_all(&root);
}

/// D-07: a new recording saved over the old one is another project.
#[tokio::test]
async fn overwritten_recording_gets_its_own_project() {
    if !ffmpeg_available() {
        return;
    }
    let (eng, _rx, root) = engine("overwrite");
    let f = root.join("rec.wav");
    let x = noise(20.0, 48000);
    wav::write_f32(&f, 48000, 2, &x[..15 * 96000]).unwrap();
    let a = eng.create(f.to_str().unwrap()).await.unwrap();
    // still being recorded: the same project
    wav::write_f32(&f, 48000, 2, &x).unwrap();
    assert_eq!(eng.create(f.to_str().unwrap()).await.unwrap().id, a.id);
    let y: Vec<f32> = x.iter().rev().copied().collect();
    wav::write_f32(&f, 48000, 2, &y).unwrap();
    assert_eq!(eng.job_fetch_audio(&a.id).unwrap_err().code, "FILE_CHANGED");
    let b = eng.create(f.to_str().unwrap()).await.unwrap();
    assert_ne!(a.id, b.id);
    assert_eq!(eng.create(f.to_str().unwrap()).await.unwrap().id, b.id);
    let _ = std::fs::remove_dir_all(&root);
}

/// D-04, D-10, D-11, JA-21: projects in other places, and ones that don't open.
#[tokio::test]
async fn other_locations_offline_in_use_and_broken() {
    let (eng, _rx, root) = engine("places");
    let drive = root.with_extension("drive");
    let other = drive.join("projects");
    let there = Store::new(&other);
    let mut p = there.create("chzzk-77", "77").unwrap();
    p.source = Some(source_info(crate::source::Container::Ts));
    p.settings.margin_before = -500.0;
    p.songs = vec![song(1.0, 2.0), song(-5.0, 1e300)];
    there.save(&mut p).unwrap();
    std::fs::create_dir_all(other.join("bad")).unwrap();
    std::fs::write(other.join("bad/project.json"), b"{ oops").unwrap();
    eng.add_root(&other).unwrap();
    let q = eng.get("chzzk-77").unwrap();
    assert_eq!((q.settings.margin_before, q.songs.len()), (30.0, 1));
    let pr = eng.problems();
    assert_eq!((pr.broken.len(), pr.broken[0].name.as_str(), pr.offline.len()), (1, "bad", 0));
    // another engine owns that folder
    #[cfg(windows)]
    {
        let lk = crate::prefs::lock_root(&other).unwrap();
        assert_eq!(eng.set_pinned("chzzk-77", true).await.unwrap_err().code, "ROOT_IN_USE");
        drop(lk);
        eng.set_pinned("chzzk-77", true).await.unwrap();
    }
    // the drive goes away: a new engine still knows what was there
    drop(eng);
    let away = root.with_extension("away");
    std::fs::rename(&drive, &away).unwrap();
    let (tx, _rx2) = tokio::sync::mpsc::unbounded_channel();
    let cfg = EngineConfig { projects_root: root.clone(), models_dir: root.join("models"), prefer_cpu: true, keep_awake: Some(false), prefs_path: None };
    let eng = Engine::new(cfg, tx);
    assert_eq!(eng.create("77").await.unwrap_err().code, "LOCATION_OFFLINE");
    assert_eq!(eng.problems().offline.len(), 1);
    for d in [&root, &away] {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// B-10: the video's media clock jumps by 2 s in the middle of the broadcast;
/// what comes after the jump is lined up on its own.
#[tokio::test]
async fn alignment_follows_a_jump_of_the_media_clock() {
    if !ffmpeg_available() {
        return;
    }
    let (eng, _rx, root) = engine("jump");
    let mut p = eng.store.create("j1", "test").unwrap();
    let wavp = root.join("src.wav");
    let x = noise(80.0, 48000);
    wav::write_f32(&wavp, 48000, 2, &x).unwrap();
    let aac = eng.store.path("j1", "audio.aac");
    encode(&wavp, &aac, &["-c:a", "aac", "-b:a", "160k", "-f", "adts"]);
    let frames = adts_index(&aac).unwrap().len() as u32;
    p.source = Some(source_info(crate::source::Container::Ts));
    let mut st = audio_state("audio.aac", vec![375; 10]);
    st.index.frames[9] = frames - 375 * 9;
    p.audio = Some(st);
    eng.store.save(&mut p).unwrap();
    let dir = eng.store.dir("j1");
    for i in 0..10usize {
        let seg = vstore::segment_path(&dir, 0, i, crate::source::Container::Ts);
        std::fs::create_dir_all(seg.parent().unwrap()).unwrap();
        let (ss, off) = ((i * 8).to_string(), (i * 8 + if i >= 5 { 2 } else { 0 }).to_string());
        encode(&wavp, &seg, &["-ss", &ss, "-t", "8", "-c:a", "aac", "-b:a", "160k", "-output_ts_offset", &off, "-f", "mpegts"]);
    }
    let (a, b) = (eng.align_at("j1", 0, 0).unwrap().m, eng.align_at("j1", 0, 6).unwrap().m);
    assert!((b - a - 2.0).abs() < 0.05, "{a} {b}");
    let _ = std::fs::remove_dir_all(&root);
}
