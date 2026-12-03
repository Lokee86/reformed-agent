use std::time::Duration;

use tokio::process::Command;

use super::super::redact::{FINISH_HELD, HOLD_FINISH};
use super::super::supervise::{supervise, Ended, Slot};
use super::super::BUSY;
use super::{background_pid, gone, held, slot, written};

/// Serialises the tests that hold [`FINISH_HELD`]. Its lock is fair, so one test's write can
/// queue ahead of the other's held reads whilst those reads' runs keep every slot.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A shell that prints [`HOLD_FINISH`], so its stdout's redaction waits whilst a test holds
/// [`FINISH_HELD`], writes its own pid to `pid`, then runs `then`.
fn held_output(then: &str) -> Command {
    let mut command = Command::new("/bin/sh");
    command.arg("-c").arg(format!(
        "printf '%s\\n' '{}'; echo $$ > pid.tmp; mv pid.tmp pid; {then}",
        HOLD_FINISH.trim_end()
    ));
    command
}

/// 2 slots for each of `a` and `b`, the process's 4, taken together or not at all, so waiting
/// for them holds none that another test needs.
async fn all_slots(a: u64, b: u64) -> Vec<Slot> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let taken: Result<Vec<_>, _> = [a, a, b, b].into_iter().map(Slot::take).collect();
            if let Ok(slots) = taken {
                return slots;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the process's 4 slots never came free together")
}

async fn given_back(conn: u64) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while held(conn) != 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the slot was never given back");
}

#[tokio::test]
async fn a_run_keeps_its_slot_until_its_output_is_redacted() {
    let _serial = SERIAL.lock().await;
    let hold = FINISH_HELD.write().await;
    let dir = tempfile::tempdir().unwrap();
    let mut runs = Vec::new();
    for (run, taken) in all_slots(9101, 9102).await.into_iter().enumerate() {
        let folder = dir.path().join(run.to_string());
        std::fs::create_dir(&folder).unwrap();
        let command = held_output("exit 0");
        runs.push(tokio::spawn(supervise(
            command,
            folder.clone(),
            Duration::from_secs(30),
            taken,
        )));
        written(&folder.join("pid")).await;
        let leader = background_pid(&folder.join("pid"));
        assert!(gone(leader).await, "the child was never reaped");
    }
    // Past the reap, only the held redaction keeps each run's slot.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        Slot::take(9101).err().map(|e| e.0),
        Some(BUSY),
        "a third run on 9101"
    );
    assert_eq!(
        Slot::take(9103).err().map(|e| e.0),
        Some(BUSY),
        "a fifth run in all"
    );
    assert!(runs.iter().all(|run| !run.is_finished()));
    drop(hold);
    for run in runs {
        let ended = run.await.unwrap();
        assert!(
            matches!(&ended, Ended::Exited { stdout, code: Some(0), .. } if stdout == HOLD_FINISH),
            "{ended:?}"
        );
    }
    given_back(9101).await;
    given_back(9102).await;
}

#[tokio::test]
async fn a_timed_out_run_keeps_its_slot_until_its_aborted_readers_finish() {
    let _serial = SERIAL.lock().await;
    let hold = FINISH_HELD.write().await;
    let dir = tempfile::tempdir().unwrap();
    // Closing both pipes ends each read before the limit, so the stdout reader is in its held
    // redaction when the timeout aborts it.
    let command = held_output("exec >&- 2>&-; sleep 300");
    let ended = supervise(
        command,
        dir.path().to_path_buf(),
        Duration::from_secs(2),
        slot(9104).await,
    )
    .await;
    assert_eq!(ended, Ended::TimedOut);
    assert!(gone(background_pid(&dir.path().join("pid"))).await);
    assert_eq!(
        held(9104),
        1,
        "the slot was given back whilst redaction ran"
    );
    drop(hold);
    given_back(9104).await;
}
