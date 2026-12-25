//! Running other programs (ffmpeg, ffprobe, pg_dump).

use mainstay::serve::Stop;
use std::{
    io,
    os::unix::process::ExitStatusExt,
    process::{ExitStatus, Output, Stdio},
    time::Duration,
};
use tokio::{process::Command, time::timeout};

/// Runs a program to its end. It is killed when the work that waits for it is dropped, so it
/// never goes on after the server.
pub async fn output(command: &mut Command) -> io::Result<Output> {
    command
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
}

/// Whether a program ended because it was asked to, and not by a fault of its own. Ctrl-C and
/// some service managers send their signal to the server's programs too.
pub fn was_told_to_end(status: ExitStatus) -> bool {
    const SIGINT: i32 = 2;
    const SIGTERM: i32 = 15;
    matches!(status.signal(), Some(SIGINT | SIGTERM))
}

/// For work that has just failed: whether that was because the server is stopping. A program
/// can get the signal a moment before the server does, so this waits a little for it.
pub async fn is_stopping(stop: &Stop) -> bool {
    timeout(Duration::from_secs(1), stop.stopped())
        .await
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tells_a_stopped_program_from_a_failed_one() {
        for (script, told) in [
            ("kill -TERM $$", true),
            ("kill -INT $$", true),
            ("kill -SEGV $$", false),
            ("exit 1", false),
            ("exit 0", false),
        ] {
            let ended = output(Command::new("sh").args(["-c", script]))
                .await
                .unwrap();
            assert_eq!(was_told_to_end(ended.status), told, "{script}");
        }
    }
}
