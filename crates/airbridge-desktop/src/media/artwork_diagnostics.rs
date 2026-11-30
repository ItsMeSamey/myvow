use std::{
    fmt,
    io::{self, Write},
};

use crate::media_art::{LocalArtwork, LocalArtworkKey};

enum Source {
    Missing,
    RemoteOnly,
    Rejected,
    Local(LocalArtwork),
    Embedded(LocalArtwork),
}

impl Source {
    fn classify(uri: Option<&str>) -> Self {
        let Some(uri) = uri else {
            return Self::Missing;
        };
        if uri.split_once(':').is_some_and(|(scheme, _)| {
            ["http", "https", "blob", "ftp", "smb"]
                .into_iter()
                .any(|remote| scheme.eq_ignore_ascii_case(remote))
        }) {
            // Never dereference network URLs or publisher-private blobs.
            return Self::RemoteOnly;
        }
        let Some(artwork) = LocalArtwork::from_mpris_uri(uri) else {
            return Self::Rejected;
        };
        match artwork.key() {
            LocalArtworkKey::File { .. } => Self::Local(artwork),
            LocalArtworkKey::Embedded(_) => Self::Embedded(artwork),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Decode {
    Produced,
    Failed,
    TimedOut,
    Submitted,
}

#[derive(Default, PartialEq, Eq)]
pub(super) struct Acquisition {
    missing: usize,
    remote_only: usize,
    rejected: usize,
    local: usize,
    embedded: usize,
    produced: usize,
    failed: usize,
    timed_out: usize,
    submitted: usize,
}

impl Acquisition {
    pub(super) fn source(&mut self, uri: Option<&str>) -> Option<LocalArtwork> {
        match Source::classify(uri) {
            Source::Missing => self.missing += 1,
            Source::RemoteOnly => self.remote_only += 1,
            Source::Rejected => self.rejected += 1,
            Source::Local(artwork) => {
                self.local += 1;
                return Some(artwork);
            }
            Source::Embedded(artwork) => {
                self.embedded += 1;
                return Some(artwork);
            }
        }
        None
    }

    pub(super) fn decoded(&mut self, decode: Decode) {
        match decode {
            Decode::Produced => self.produced += 1,
            Decode::Failed => self.failed += 1,
            Decode::TimedOut => self.timed_out += 1,
            Decode::Submitted => {
                self.produced += 1;
                self.submitted += 1;
            }
        }
    }

    fn update(&mut self, current: Self) -> bool {
        if *self == current {
            return false;
        }
        *self = current;
        true
    }

    pub(super) fn record(&mut self, current: Self) {
        if self.update(current) {
            let _ = writeln!(io::stderr().lock(), "{self}");
        }
    }
}

impl fmt::Display for Acquisition {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            output,
            "VOWArtwork missing={} remote_only={} rejected={} local={} embedded={} produced={} failed={} timed_out={} submitted={}",
            self.missing, self.remote_only, self.rejected, self.local, self.embedded,
            self.produced, self.failed, self.timed_out, self.submitted
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_source_states_without_logging_source_details() {
        let observe = || {
            let mut report = Acquisition::default();
            assert!(report.source(None).is_none());
            assert!(report
                .source(Some("https://example.invalid/hidden-cover"))
                .is_none());
            assert!(report
                .source(Some("file:///tmp/absent-vow-cover"))
                .is_none());
            let fixture = crate::media_art::local_cover_fixture();
            let cover = report.source(Some(fixture.uri())).unwrap();
            // The native image runtime is optional on installations with audio only.
            let jpeg = cover.normalize_fixture();
            if jpeg.starts_with(b"\xff\xd8\xff") {
                report.decoded(Decode::Produced);
            } else {
                report.decoded(Decode::Failed);
            }
            report
        };

        let report = observe();
        assert_eq!(report.produced + report.failed, 1);
        assert_eq!(
            report.to_string(),
            format!(
                "VOWArtwork missing=1 remote_only=1 rejected=1 local=1 embedded=0 produced={} failed={} timed_out=0 submitted=0",
                report.produced, report.failed
            )
        );
        let mut previous = Acquisition::default();
        assert!(previous.update(report));
        assert!(!previous.update(observe()));
    }
}
