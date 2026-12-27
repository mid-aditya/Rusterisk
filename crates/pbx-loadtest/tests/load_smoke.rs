use pbx_loadtest::{run_load, Mode};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loadtest_runs_media_and_signaling_calls() {
    let media = run_load(&[10], Mode::Media).await;
    let media_level = &media.levels[0];
    assert_eq!(media_level.calls, 10);
    assert_eq!(media_level.succeeded, 10);
    assert_eq!(media_level.failed, 0);
    assert!(media_level.setup_ms.p95 > 0.0);

    let signaling = run_load(&[10], Mode::Signaling).await;
    let signaling_level = &signaling.levels[0];
    assert_eq!(signaling_level.succeeded, 10);
    assert_eq!(signaling_level.failed, 0);
    assert!(signaling_level.wall_ms > 0.0);
}
