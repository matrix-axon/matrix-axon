//! What a recovery reset would delete from the homeserver's room-key backups,
//! compared with the keys Axon holds (ADR 0152, amendment of 2026-12-30).

/// How the entries of one backup version were compared with local keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupComparison {
    /// Axon decrypted the entries and compared the keys themselves.
    Decrypted,
    /// Axon has no key for this version, so it compared the unencrypted session
    /// ids and first message indexes. The homeserver could have changed either.
    Metadata,
    /// The entries were not compared.
    None(BackupUnreadable),
}

/// Why the entries of a backup version were not compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupUnreadable {
    UnsupportedAlgorithm,
    /// The version is larger than what is left of the data Axon reads for one
    /// report, which the versions before it share.
    TooLarge,
    /// The version kept changing while it was read.
    Changed,
    TimedOut,
    /// The homeserver failed the request, or answered with something unreadable.
    ReadFailed,
}

/// Keys in one room that Axon does not hold in full.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupRoomCoverage {
    pub room_id: String,
    pub missing: u64,
    pub narrower: u64,
}

/// One backup version the reset would delete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupVersionCoverage {
    pub version: String,
    /// The homeserver's own count of the keys in this version.
    pub total: u64,
    pub comparison: BackupComparison,
    /// Axon's copy decrypts at least as much as the backed-up one.
    pub covered: u64,
    /// Axon has no copy.
    pub missing: u64,
    /// Axon's copy starts at a later message than the backed-up one.
    pub narrower: u64,
    /// Entries that could not be read or matched with Axon's copy, and entries
    /// the homeserver counted without returning.
    pub unverified: u64,
    /// How many of the missing and narrower keys an import can bring in.
    pub importable: u64,
    /// Rooms with missing or narrower keys, most affected first.
    pub rooms: Vec<BackupRoomCoverage>,
}

impl BackupVersionCoverage {
    pub fn at_risk(&self) -> u64 {
        self.missing + self.narrower
    }

    fn fully_compared(&self) -> bool {
        self.comparison == BackupComparison::Decrypted && self.unverified == 0
    }
}

/// The report's one-word answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupCoverageOutcome {
    /// The homeserver has no backup to delete.
    NoBackup,
    /// Axon holds every key in every backup version.
    Covered,
    /// A backup Axon can decrypt holds keys that Axon does not.
    KeysAtRisk,
    /// Axon could not compare everything, and found nothing missing in what it
    /// decrypted.
    Uncertain,
}

/// Coverage of every backup version Axon found, scoped to `revision`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupCoverage {
    /// Identifies the versions inspected and their contents.
    pub revision: String,
    /// Whether `versions` lists every version the reset would delete. The
    /// client-server API cannot list them, so this can be false.
    pub versions_complete: bool,
    pub versions: Vec<BackupVersionCoverage>,
}

impl BackupCoverage {
    /// Whether every key in every version was decrypted and compared.
    pub fn complete(&self) -> bool {
        self.versions_complete
            && self
                .versions
                .iter()
                .all(BackupVersionCoverage::fully_compared)
    }

    pub fn can_import(&self) -> bool {
        self.versions.iter().any(|version| version.importable > 0)
    }

    pub fn outcome(&self) -> BackupCoverageOutcome {
        let at_risk = self.versions.iter().any(|version| {
            version.comparison == BackupComparison::Decrypted && version.at_risk() > 0
        });
        if at_risk {
            BackupCoverageOutcome::KeysAtRisk
        } else if !self.complete() {
            BackupCoverageOutcome::Uncertain
        } else if self.versions.is_empty() {
            BackupCoverageOutcome::NoBackup
        } else {
            BackupCoverageOutcome::Covered
        }
    }
}

/// The result of importing the keys a report found at risk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupImport {
    /// Importable keys that are now covered.
    pub imported: u64,
    /// Importable keys that are still missing or narrower.
    pub failed: u64,
    /// The same backup contents compared again after the import.
    pub coverage: BackupCoverage,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(comparison: BackupComparison) -> BackupVersionCoverage {
        BackupVersionCoverage {
            version: "1".to_owned(),
            total: 2,
            comparison,
            covered: 2,
            missing: 0,
            narrower: 0,
            unverified: 0,
            importable: 0,
            rooms: Vec::new(),
        }
    }

    fn report(versions: Vec<BackupVersionCoverage>) -> BackupCoverage {
        BackupCoverage {
            revision: "r".to_owned(),
            versions_complete: true,
            versions,
        }
    }

    #[test]
    fn covered_needs_every_version_listed_decrypted_and_matched() {
        let decrypted = version(BackupComparison::Decrypted);
        let covered = report(vec![decrypted.clone()]);
        assert_eq!(covered.outcome(), BackupCoverageOutcome::Covered);
        assert!(covered.complete());

        let mut unlisted = covered.clone();
        unlisted.versions_complete = false;
        let mut unmatched = covered.clone();
        unmatched.versions[0].unverified = 1;
        let metadata = report(vec![decrypted.clone(), version(BackupComparison::Metadata)]);
        let unread = report(vec![
            decrypted,
            version(BackupComparison::None(BackupUnreadable::TooLarge)),
        ]);
        for uncertain in [unlisted, unmatched, metadata, unread] {
            assert_eq!(uncertain.outcome(), BackupCoverageOutcome::Uncertain);
            assert!(!uncertain.complete());
        }
    }

    #[test]
    fn no_backup_is_only_claimed_on_a_complete_empty_list() {
        assert_eq!(report(vec![]).outcome(), BackupCoverageOutcome::NoBackup);
    }

    #[test]
    fn at_risk_wins_over_uncertainty_but_metadata_alone_is_uncertain() {
        let mut missing = version(BackupComparison::Decrypted);
        missing.missing = 1;
        missing.importable = 1;
        let mixed = report(vec![missing, version(BackupComparison::Metadata)]);
        assert_eq!(mixed.outcome(), BackupCoverageOutcome::KeysAtRisk);
        assert!(!mixed.complete());
        assert!(mixed.can_import());

        let mut claimed = version(BackupComparison::Metadata);
        claimed.narrower = 1;
        let claimed = report(vec![claimed]);
        assert_eq!(claimed.outcome(), BackupCoverageOutcome::Uncertain);
        assert!(!claimed.can_import());
    }
}
