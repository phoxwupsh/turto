//! The pre-playback wait YouTube imposes on a format.
//!
//! When the player response carries a pre-roll ad, googlevideo refuses the media
//! (`403`) until the ad would have played -- or, for a skippable one, until it could
//! have been skipped. yt-dlp works the deadline out and reports it as the format's
//! `available_at` (a Unix timestamp), and its own downloader sleeps until then. The
//! bot fetches bytes itself, so it has to honour the same deadline: a request made
//! before it is rejected, and re-extracting cannot help, since a fresh player response
//! starts a fresh ad.

use super::cancel::Cancel;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The longest wait honoured. Real deadlines are seconds to a minute or so; past this
/// the timestamp is more likely garbage than an ad, and a request that fails is better
/// than a track that silently never starts.
const MAX_WAIT: Duration = Duration::from_secs(120);

/// How long until `available_at`, as of `now`: zero if it has passed (or is absent),
/// never more than [`MAX_WAIT`].
fn delay_until(available_at: Option<f64>, now: SystemTime) -> Duration {
    let Some(at) = available_at.filter(|at| at.is_finite() && *at > 0.0) else {
        return Duration::ZERO;
    };
    let now = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let wait = at - now;
    if wait <= 0.0 {
        return Duration::ZERO;
    }
    Duration::from_secs_f64(wait).min(MAX_WAIT)
}

/// Wait until the format's media may be fetched. Returns `true` once it may, or
/// `false` if the track is cancelled first.
pub(super) async fn wait(available_at: Option<f64>, cancel: &Cancel) -> bool {
    let delay = delay_until(available_at, SystemTime::now());
    if delay.is_zero() {
        return !cancel.is_cancelled();
    }
    tracing::info!(
        wait_secs = delay.as_secs_f64(),
        "media is held behind a pre-roll ad; waiting until it is available"
    );
    // Build the waiter before checking, so a cancel in between is still observed.
    let cancelled = cancel.notified();
    if cancel.is_cancelled() {
        return false;
    }
    tokio::select! {
        () = tokio::time::sleep(delay) => true,
        () = cancelled => false,
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use std::sync::Arc;

    fn at(secs: f64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs_f64(secs)
    }

    #[test]
    fn absent_or_past_deadline_means_no_wait() {
        let now = at(1_000.0);
        assert_eq!(delay_until(None, now), Duration::ZERO);
        assert_eq!(delay_until(Some(999.0), now), Duration::ZERO);
        assert_eq!(delay_until(Some(1_000.0), now), Duration::ZERO);
    }

    #[test]
    fn future_deadline_waits_the_difference_including_fractions() {
        let now = at(1_000.0);
        assert_eq!(delay_until(Some(1_006.0), now), Duration::from_secs(6));
        assert_eq!(
            delay_until(Some(1_005.5), now),
            Duration::from_millis(5_500)
        );
    }

    #[test]
    fn nonsense_deadlines_are_ignored_or_capped() {
        let now = at(1_000.0);
        assert_eq!(delay_until(Some(f64::NAN), now), Duration::ZERO);
        assert_eq!(delay_until(Some(f64::INFINITY), now), Duration::ZERO);
        assert_eq!(delay_until(Some(-5.0), now), Duration::ZERO);
        assert_eq!(delay_until(Some(1_000_000.0), now), MAX_WAIT);
    }

    fn unix_now() -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
    }

    /// The wait really sleeps until the deadline, and not before.
    #[tokio::test]
    async fn waits_until_the_deadline() {
        let cancel = Cancel::default();
        let started = std::time::Instant::now();
        assert!(wait(Some(unix_now() + 0.3), &cancel).await);
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_millis(250) && waited < Duration::from_secs(2),
            "waited {waited:?}"
        );
    }

    /// Dropping the track releases a waiting fetch at once.
    #[tokio::test]
    async fn cancel_releases_the_wait() {
        let cancel = Arc::new(Cancel::default());
        let waiter = tokio::spawn({
            let cancel = cancel.clone();
            async move { wait(Some(unix_now() + 60.0), &cancel).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();
        let released = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("a cancel must release the wait promptly")
            .unwrap();
        assert!(!released, "a cancelled wait must report it");
    }

    #[tokio::test]
    async fn an_already_cancelled_track_does_not_proceed() {
        let cancel = Cancel::default();
        cancel.cancel();
        assert!(!wait(None, &cancel).await);
    }

    /// yt-dlp writes `available_at` as an int, or a float when the ad's skip offset is
    /// fractional; either must parse, or the whole track's metadata fails. It is a
    /// deadline for one extract, so a persisted queue never carries it.
    #[test]
    fn metadata_reads_int_and_float_deadlines_and_never_persists_them() {
        use crate::ytdl::YouTubeDlMetadata;
        let parse = |v: serde_json::Value| YouTubeDlMetadata::deserialize(&v).unwrap();
        use serde::Deserialize;
        let int = parse(serde_json::json!({"url": "u", "available_at": 1796489400}));
        assert_eq!(int.available_at, Some(1796489400.0));
        let float = parse(serde_json::json!({"url": "u", "available_at": 1796489405.5}));
        assert_eq!(float.available_at, Some(1796489405.5));
        assert_eq!(parse(serde_json::json!({"url": "u"})).available_at, None);

        let saved = serde_json::to_value(&float).unwrap();
        assert!(saved.get("available_at").is_none(), "persisted: {saved}");
    }
}
