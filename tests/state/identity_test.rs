//! Process-identity pins for the relocated identity helpers
//! (`caduceus::state::identity`, formerly under the issue queue
//! store deleted in P6-3b, #958).

use std::fs;

use caduceus::state::identity::process_start_identity;
use uuid::Uuid;

#[test]
fn identity_format_uuid_epoch_start_ticks() {
    let temp = tempfile::tempdir().expect("tempdir");
    let identity = process_start_identity(temp.path(), std::process::id());
    let segments: Vec<_> = identity.split(':').collect();

    assert_eq!(segments.len(), 3);
    assert!(
        Uuid::parse_str(segments[0]).is_ok(),
        "uuid: {}",
        segments[0]
    );
    assert!(segments[1].parse::<u64>().is_ok(), "epoch: {}", segments[1]);
    assert!(
        segments[2].parse::<u64>().is_ok(),
        "start ticks: {}",
        segments[2]
    );
}

#[test]
fn daemon_identity_file_created_with_uuid_v4_and_0600_mode() {
    let temp = tempfile::tempdir().expect("tempdir");
    let _ = process_start_identity(temp.path(), std::process::id());

    let path = temp.path().join("daemon-identity");
    assert!(path.is_file());
    let contents = fs::read_to_string(&path).expect("daemon identity");
    assert!(Uuid::parse_str(&contents).is_ok(), "uuid: {contents:?}");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mode = fs::metadata(&path)
            .expect("identity metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "daemon identity mode: {mode:o}");
    }
}

#[test]
fn daemon_identity_uuid_stable_across_same_boot_reads() {
    let temp = tempfile::tempdir().expect("tempdir");
    let first = process_start_identity(temp.path(), std::process::id());
    let first_uuid = first.split(':').next().expect("uuid half").to_string();

    let second = process_start_identity(temp.path(), std::process::id());
    let second_uuid = second.split(':').next().expect("uuid half").to_string();

    assert_eq!(first_uuid, second_uuid);
    assert_eq!(
        fs::read_to_string(temp.path().join("daemon-identity")).unwrap(),
        first_uuid
    );
}

#[test]
fn boot_epoch_never_moves_backwards() {
    let temp = tempfile::tempdir().expect("tempdir");
    let first = process_start_identity(temp.path(), std::process::id());
    let first_epoch = first
        .split(':')
        .nth(1)
        .expect("epoch half")
        .parse::<u64>()
        .expect("epoch integer");

    let second = process_start_identity(temp.path(), std::process::id());
    let second_epoch = second
        .split(':')
        .nth(1)
        .expect("epoch half")
        .parse::<u64>()
        .expect("epoch integer");

    // A real reboot cannot be induced safely by a unit test. The platform
    // clock is the direct seam here; successive reads must never move
    // backwards, and a reboot would move the boot-time epoch to a new value.
    assert!(second_epoch >= first_epoch);
}
