//! End-to-end IPC + OS shared-memory (`ShmFrame` / `TextureCanvas` / `MediaVideo` / `MediaAudio`)
//! integration tests spawning the real `rushhush-plugin-screenshare` sidecar binary.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use rushhush_core::plugin_host::{
    HostEvent, PluginHost, PluginRuntimeState, ScreenshareStartParams, CAP_MEDIA_SCREEN,
    CAP_MESH_EASYTIER, CAP_VOICE_OPUS, EASYTIER_PLUGIN_ID, SCREENSHARE_PLUGIN_ID,
};
use rushhush_core::plugin_ipc::{
    decode_json, decode_shm_frame, encode_json, generate_ipc_token, ipc_endpoint_path, read_frame,
    verify_token_constant_time, write_frame, ControlReqPayload, FrameKind, HelloPayload,
    MediaAudioFrame, MediaVideoFrame, PluginIpcServer, VideoCodecId, ENV_PLUGIN_ID, ENV_PLUGIN_IPC,
    ENV_PLUGIN_TOKEN, MEDIA_AUDIO_FLAG_SCREEN_AUDIO, PLUGIN_API_VERSION,
};
use rushhush_core::plugin_manifest::{
    builtin_easytier_descriptor, PluginDescriptor, PluginManifest, PluginSource,
};
use rushhush_core::plugin_shm::ShmRingReader;
use rushhush_core::plugin_ui::{PluginSlot, UiNode};
use tokio::sync::mpsc;

fn screenshare_descriptor() -> PluginDescriptor {
    let bin_path = PathBuf::from(env!("CARGO_BIN_EXE_rushhush-plugin-screenshare"));
    let plugin_dir = bin_path.parent().map(PathBuf::from).unwrap_or_default();
    PluginDescriptor {
        manifest: PluginManifest {
            id: SCREENSHARE_PLUGIN_ID.to_string(),
            name: "Screen Share".to_string(),
            version: "0.1.0".to_string(),
            description: "Integration test Screen Share sidecar plugin".to_string(),
            api_version: 1,
            capabilities: vec![CAP_MEDIA_SCREEN.to_string()],
            ui_slots: vec![
                "SettingsPluginPanel".to_string(),
                "VoiceDockAction".to_string(),
                "WorkspaceCustomTab".to_string(),
                "OverlayBadge".to_string(),
            ],
            auto_start: true,
            entrypoints: BTreeMap::new(),
            sha256: BTreeMap::new(),
        },
        source: PluginSource::BundledDir,
        plugin_dir,
        binary_path: Some(bin_path),
        sha256_verified: true,
    }
}

fn contains_texture_canvas(nodes: &[UiNode], target_id: &str) -> bool {
    for n in nodes {
        match n {
            UiNode::TextureCanvas { id, .. } if id == target_id => return true,
            UiNode::Column { children, .. }
            | UiNode::Row { children, .. }
            | UiNode::Card { children, .. } => {
                if contains_texture_canvas(children, target_id) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn kill_pid(pid: u32) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .status();
    }
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .status();
    }
}

#[tokio::test]
async fn screenshare_sidecar_full_ipc_shm_media_and_crash_isolation() {
    // Co-run screenshare sidecar alongside builtin EasyTier/voice capabilities to verify
    // crash isolation never disturbs voice capabilities or peer plugins.
    let host = PluginHost::with_descriptors(
        vec![builtin_easytier_descriptor(), screenshare_descriptor()],
        vec![],
    );
    let (vid_tx, mut vid_rx) = mpsc::channel::<(String, MediaVideoFrame)>(64);
    let (aud_tx, mut aud_rx) = mpsc::channel::<(String, MediaAudioFrame)>(64);
    host.set_media_video_sink(Some(vid_tx));
    host.set_media_audio_sink(Some(aud_tx));
    host.start_enabled_plugins();

    // 1. Wait for Hello handshake -> Running and TextureCanvas UI specs published.
    let mut ready = false;
    for _ in 0..120 {
        let snaps = host.snapshots();
        if let Some(snap) = snaps.iter().find(|s| s.id == SCREENSHARE_PLUGIN_ID) {
            if snap.state == PluginRuntimeState::Running
                && snap
                    .ui_specs
                    .get(&PluginSlot::SettingsPluginPanel)
                    .map(|n| contains_texture_canvas(n, "screenshare_preview"))
                    .unwrap_or(false)
                && snap.ui_specs.contains_key(&PluginSlot::VoiceDockAction)
                && snap.ui_specs.contains_key(&PluginSlot::OverlayBadge)
                && snap.ui_specs.contains_key(&PluginSlot::WorkspaceCustomTab)
            {
                ready = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        ready,
        "screenshare sidecar did not reach Running with TextureCanvas UI specs: {:?}",
        host.snapshots()
    );
    assert!(host.has_capability(CAP_VOICE_OPUS));
    assert!(host.has_capability(CAP_MESH_EASYTIER));
    assert!(host.has_capability(CAP_MEDIA_SCREEN));

    // 2. List capture sources over ControlReq/ControlResp.
    let sources = host
        .screenshare_list_sources()
        .await
        .expect("screenshare.list_sources failed");
    assert!(
        sources.iter().any(|s| s.id == "synthetic-bars"),
        "expected synthetic-bars source in {sources:?}"
    );

    // 3. Start synthetic capture (320x180 @ 30fps, VP8 + screen audio).
    let _ = host.drain_events();
    let started = host
        .screenshare_start(ScreenshareStartParams {
            source_id: Some("synthetic-bars".to_string()),
            width: Some(320),
            height: Some(180),
            fps: Some(30),
            codec: Some(VideoCodecId::Vp8),
            include_audio: true,
            canvas_id: Some("screenshare_preview".to_string()),
        })
        .await
        .expect("screenshare.start failed");
    assert!(started.sharing);
    assert_eq!(started.width, 320);
    assert_eq!(started.height, 180);
    let shm_name = started
        .shm_name
        .clone()
        .expect("expected active shm_name in status");
    assert!(shm_name.starts_with("rushhush-shm-"));

    // 4. Verify real ShmFrame (kind=9) + RGBA pixel read from OS shared memory!
    let mut first_snap = None;
    let mut second_snap = None;
    for _ in 0..120 {
        if let Ok(Some(snap)) =
            host.read_shm_frame_rgba(SCREENSHARE_PLUGIN_ID, "screenshare_preview")
        {
            match &first_snap {
                None => first_snap = Some(snap),
                Some(prev) if snap.seq > prev.seq => {
                    second_snap = Some(snap);
                    break;
                }
                _ => {}
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let s1 = first_snap.expect("expected first RGBA snapshot from OS shared memory");
    let s2 = second_snap.expect("expected advancing second RGBA snapshot from OS shared memory");
    assert_eq!(s1.width, 320);
    assert_eq!(s1.height, 180);
    assert_eq!(s1.rgba.len(), 320 * 180 * 4);
    assert_eq!(s2.rgba.len(), 320 * 180 * 4);
    assert!(s2.seq > s1.seq);
    // Synthetic backend stamps frame_idx in pixel (0,0) and draws opaque SMPTE color bars.
    assert_ne!(&s1.rgba[0..3], &s2.rgba[0..3], "expected pixel marker to advance across frames");
    assert_eq!(s1.rgba[3], 255);
    assert!(s1.rgba.iter().any(|&b| b == 235), "expected SMPTE color bar pixels");

    // 5. Verify MediaVideo (kind=8) and MediaAudio (kind=7) delivered through host media sinks!
    let (vid_pid, vid_frame) = tokio::time::timeout(Duration::from_secs(2), vid_rx.recv())
        .await
        .expect("timed out waiting for MediaVideo frame")
        .expect("video sink closed");
    assert_eq!(vid_pid, SCREENSHARE_PLUGIN_ID);
    assert_eq!(vid_frame.codec, VideoCodecId::Vp8);
    assert!(vid_frame.keyframe, "first video frame must be a keyframe");
    assert!(!vid_frame.payload.is_empty());

    let (aud_pid, aud_frame) = tokio::time::timeout(Duration::from_secs(2), aud_rx.recv())
        .await
        .expect("timed out waiting for MediaAudio frame")
        .expect("audio sink closed");
    assert_eq!(aud_pid, SCREENSHARE_PLUGIN_ID);
    assert_ne!(aud_frame.flags & MEDIA_AUDIO_FLAG_SCREEN_AUDIO, 0);
    assert!(!aud_frame.payload.is_empty());

    let counts = host.media_frame_counts(SCREENSHARE_PLUGIN_ID);
    assert!(counts.shm_frames >= 2);
    assert!(counts.media_video_frames >= 1);
    assert!(counts.media_audio_frames >= 1);

    // 6. Stop capture cleanly and verify sharing=false.
    let stopped = host
        .screenshare_stop()
        .await
        .expect("screenshare.stop failed");
    assert!(!stopped.sharing);
    assert!(stopped.shm_name.is_none());

    // 7. Crash isolation: restart capture, hard-kill sidecar PID, confirm ONLY screenshare crashes
    // while voice capability & EasyTier plugin stay 100% healthy!
    let restarted = host
        .screenshare_start(ScreenshareStartParams {
            width: Some(160),
            height: Some(90),
            fps: Some(20),
            ..Default::default()
        })
        .await
        .expect("restart capture failed");
    assert!(restarted.sharing);

    let pid = host
        .plugin_pid(SCREENSHARE_PLUGIN_ID)
        .expect("expected screenshare PID");
    let _ = host.drain_events();
    kill_pid(pid);

    let mut crashed = false;
    let mut saw_crash_event = false;
    let mut saw_caps_changed = false;
    for _ in 0..120 {
        for ev in host.drain_events() {
            match ev {
                HostEvent::PluginCrashed { plugin_id, .. }
                    if plugin_id == SCREENSHARE_PLUGIN_ID =>
                {
                    saw_crash_event = true;
                }
                HostEvent::CapabilitiesChanged { .. } => {
                    saw_caps_changed = true;
                }
                _ => {}
            }
        }
        if let Some(snap) = host.plugin_snapshot(SCREENSHARE_PLUGIN_ID) {
            if matches!(snap.state, PluginRuntimeState::Crashed(_)) && snap.ui_specs.is_empty() {
                crashed = true;
            }
        }
        if crashed && saw_crash_event && saw_caps_changed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    assert!(crashed, "expected screenshare plugin Crashed with cleared UI specs");
    assert!(saw_crash_event, "expected PluginCrashed event");
    assert!(saw_caps_changed, "expected CapabilitiesChanged event");
    assert!(!host.has_capability(CAP_MEDIA_SCREEN));
    assert!(host.latest_shm_frame(SCREENSHARE_PLUGIN_ID, "screenshare_preview").is_none());
    // Voice & EasyTier plugin MUST remain completely unaffected!
    assert!(host.has_capability(CAP_VOICE_OPUS));
    assert!(host.has_capability(CAP_MESH_EASYTIER));
    let et_snap = host
        .plugin_snapshot(EASYTIER_PLUGIN_ID)
        .expect("easytier snapshot");
    assert_eq!(et_snap.state, PluginRuntimeState::BuiltinActive);
}

#[tokio::test]
async fn screenshare_sidecar_self_exits_and_cleans_shm_on_host_eof() {
    let bin_path = PathBuf::from(env!("CARGO_BIN_EXE_rushhush-plugin-screenshare"));
    let ipc_path = ipc_endpoint_path("screenshare.eof.test");
    let token = generate_ipc_token();
    let mut server = PluginIpcServer::bind(&ipc_path).expect("bind IPC");

    let mut child = tokio::process::Command::new(&bin_path)
        .env(ENV_PLUGIN_IPC, &ipc_path)
        .env(ENV_PLUGIN_ID, SCREENSHARE_PLUGIN_ID)
        .env(ENV_PLUGIN_TOKEN, &token)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn screenshare sidecar");

    let mut stream = tokio::time::timeout(Duration::from_secs(5), server.accept())
        .await
        .expect("accept timeout")
        .expect("accept failed");

    let hello_frame = read_frame(&mut stream).await.expect("read Hello");
    assert_eq!(hello_frame.kind, FrameKind::Hello);
    let hello: HelloPayload = decode_json(&hello_frame.payload).expect("decode Hello");
    assert_eq!(hello.plugin_id, SCREENSHARE_PLUGIN_ID);
    assert_eq!(hello.api_version, PLUGIN_API_VERSION);
    assert!(verify_token_constant_time(&token, &hello.token));

    // Start synthetic capture so the sidecar allocates an OS SHM ring.
    let start_req = ControlReqPayload {
        method: "screenshare.start".to_string(),
        params: serde_json::json!({
            "width": 160,
            "height": 90,
            "fps": 30
        }),
    };
    write_frame(
        &mut stream,
        FrameKind::ControlReq,
        1,
        &encode_json(&start_req).unwrap(),
    )
    .await
    .expect("send start");

    let mut observed_shm_name: Option<String> = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let frame = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut stream))
            .await
            .expect("frame timeout")
            .expect("read frame");
        if frame.kind == FrameKind::ShmFrame {
            let payload = decode_shm_frame(&frame.payload).expect("decode ShmFrame");
            let reader = ShmRingReader::open(&payload.shm_name).expect("open SHM while live");
            let snap = reader
                .read_slot_rgba(payload.slot_id)
                .expect("read live SHM frame");
            assert_eq!(snap.width, 160);
            assert_eq!(snap.height, 90);
            observed_shm_name = Some(payload.shm_name);
            break;
        }
    }
    let shm_name = observed_shm_name.expect("expected live ShmFrame before EOF");

    // Simulate sudden host disconnect / crash by dropping the IPC stream and listener.
    drop(stream);
    drop(server);

    // Sidecar MUST observe EOF, drop its ShmRingWriter, and self-exit cleanly without orphan leak.
    let exit_status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .expect("screenshare sidecar failed to self-exit on host EOF")
        .expect("wait on sidecar");
    assert!(
        exit_status.success(),
        "expected clean exit on host EOF, got {exit_status:?}"
    );

    // OS shared memory must be cleaned up after sidecar self-exit!
    #[cfg(unix)]
    assert!(
        !rushhush_core::plugin_shm::unix_shm_file_path(&shm_name).exists(),
        "Unix SHM file leaked after sidecar EOF exit"
    );
    assert!(
        ShmRingReader::open(&shm_name).is_err(),
        "OS SHM mapping should be gone after sidecar EOF exit"
    );
}
