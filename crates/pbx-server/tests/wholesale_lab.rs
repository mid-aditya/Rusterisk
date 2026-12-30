use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

use chrono::{DateTime, Datelike, Months, NaiveTime};
use pbx_api::{MarginStatus, Tenancy, TenancyConfig};
use uuid::Uuid;

#[test]
#[ignore = "requires Python 3 and local UDP/HTTP sockets"]
fn wholesale_lab_invoice_matches_binary_cdrs() {
    let dir = std::env::temp_dir().join(format!("rusterisk-wholesale-gate-{}", Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let snapshot = dir.join("tenant-snapshot.sqlite");
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/smoke-tenant-lab.py");
    let python = std::env::var_os("PYTHON").unwrap_or_else(|| {
        if cfg!(windows) {
            "python".into()
        } else {
            "python3".into()
        }
    });
    let status = Command::new(python)
        .arg(script)
        .arg(env!("CARGO_BIN_EXE_pbx-server"))
        .arg("--snapshot")
        .arg(&snapshot)
        .status()
        .expect("could not start the Python wholesale lab smoke test");
    assert!(
        status.success(),
        "wholesale lab smoke test exited with {status}"
    );

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(reconcile_snapshot(&snapshot));
    drop(runtime);
    for attempt in 0..20 {
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => break,
            Err(error) if cfg!(windows) && error.raw_os_error() == Some(32) && attempt < 19 => {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(error) => panic!("cannot remove wholesale gate snapshot: {error}"),
        }
    }
}

async fn reconcile_snapshot(snapshot: &Path) {
    let tenancy = Tenancy::open(&TenancyConfig {
        state_path: snapshot.to_owned(),
        platform_subjects: vec!["wholesale-test".into()],
    })
    .await
    .unwrap();
    let report = tenancy
        .wholesale_margin_report("lab-b", 0, i64::MAX, 10)
        .await
        .unwrap();
    assert_eq!(report.calls.len(), 2);
    assert_eq!(report.unreconciled_calls, 0);
    let mut by_month = BTreeMap::new();
    let mut checkpoints = 0;
    let mut finals = 0;
    for call in &report.calls {
        assert_eq!(call.status, MarginStatus::Reconciled);
        let duration = call.duration.unwrap();
        assert_eq!(duration.from_checkpoint, call.interrupted);
        let net = i64::try_from(duration.elapsed.as_millis()).unwrap() * 10_000;
        assert_eq!(call.retail_micros, Some(net));
        if duration.from_checkpoint {
            checkpoints += 1;
        } else {
            finals += 1;
            assert_eq!(net, 6_000_000);
        }
        let month = DateTime::from_timestamp_millis(call.ended_ms)
            .unwrap()
            .date_naive()
            .with_day(1)
            .unwrap();
        by_month
            .entry(month)
            .or_insert_with(BTreeMap::new)
            .insert(call.cdr_id, net);
    }
    assert_eq!((finals, checkpoints), (1, 1));
    let exposure = tenancy
        .postpaid_credit("lab-b")
        .await
        .unwrap()
        .unwrap()
        .exposure_minor()
        .unwrap();
    let mut due_minor = 0;
    for (month, expected) in by_month {
        let after_close = month
            .checked_add_months(Months::new(1))
            .unwrap()
            .and_time(NaiveTime::MIN)
            .and_utc();
        let invoice = tenancy
            .issue_postpaid_invoice("lab-b", month, after_close)
            .await
            .unwrap();
        assert_eq!(invoice.currency, "USD");
        assert_eq!(invoice.policy.minor_digits(), 2);
        assert_eq!(invoice.policy.tax_basis_points(), 1000);
        let actual: BTreeMap<_, _> = invoice
            .items
            .iter()
            .map(|item| (item.cdr_id, item.net_micros))
            .collect();
        assert_eq!(actual, expected);
        let subtotal = (expected.values().sum::<i64>() + 5_000) / 10_000;
        let tax = (subtotal + 5) / 10;
        assert_eq!(invoice.totals.subtotal_minor, subtotal);
        assert_eq!(invoice.totals.tax_minor, tax);
        assert_eq!(invoice.totals.total_minor, subtotal + tax);
        assert_eq!(
            tenancy
                .issue_postpaid_invoice("lab-b", month, after_close)
                .await
                .unwrap(),
            invoice
        );
        due_minor += invoice.totals.total_minor;
    }
    let credit = tenancy.postpaid_credit("lab-b").await.unwrap().unwrap();
    assert_eq!(credit.unbilled_micros, 0);
    assert_eq!(credit.unpaid_minor, due_minor);
    assert_eq!(credit.exposure_minor().unwrap(), exposure);
    assert!(tenancy.postpaid_credit("lab-a").await.unwrap().is_none());
    println!("PASS: postpaid invoice items and USD cents reconciled against binary CDRs without releasing exposure");
}
