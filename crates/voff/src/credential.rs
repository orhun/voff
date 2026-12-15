//! Provider credentials: kept in the operating system's keychain (macOS
//! Keychain, the Secret Service on Linux), never in the workspace's SQLite
//! database. An environment variable named like the reference wins over
//! the keychain.
//!
//! Older versions kept them in the database's `credentials` table;
//! [`migrate`] moves them: write to the keychain, read back and compare,
//! and only then delete from the database. If the keychain cannot be used
//! nothing is deleted.

use std::sync::{Arc, RwLock};
use thiserror::Error;
use voff_storage::{RepositoryError, SqliteRepository};

/// In-memory credential state shared by provider adapters and the terminal UI.
#[derive(Clone, Default)]
pub struct CredentialSlot(Arc<RwLock<Option<String>>>);

impl CredentialSlot {
    #[must_use]
    pub fn new(secret: Option<String>) -> Self {
        Self(Arc::new(RwLock::new(secret)))
    }

    #[must_use]
    pub fn get(&self) -> Option<String> {
        self.0.read().ok().and_then(|secret| secret.clone())
    }

    #[must_use]
    pub fn is_available(&self) -> bool {
        self.get().is_some_and(|secret| !secret.trim().is_empty())
    }

    pub fn set(&self, secret: String) {
        if let Ok(mut current) = self.0.write() {
            *current = Some(secret);
        }
    }
}

#[derive(Debug, Error)]
pub enum CredentialError {
    #[error("credential is empty")]
    Empty,
    #[error("local credential database is unavailable: {0}")]
    Store(#[from] RepositoryError),
    /// The keychain refused or is missing. The message never holds the
    /// secret.
    #[error(
        "the system keychain is unavailable ({0}); set the key in an environment variable instead"
    )]
    Keychain(String),
    #[error("the system keychain returned a different value than was written")]
    Mismatch,
}

/// Where secrets are kept: the operating system's keychain, or a fake in
/// tests. Errors never hold the secret.
pub trait SecretStore: Send + Sync {
    /// The secret under `account`, or None if there is none.
    ///
    /// # Errors
    /// The store cannot be read.
    fn get(&self, account: &str) -> Result<Option<String>, String>;

    /// Keep `secret` under `account`, replacing any earlier value.
    ///
    /// # Errors
    /// The store cannot be written.
    fn set(&self, account: &str, secret: &str) -> Result<(), String>;
}

/// The operating system's keychain: macOS Keychain or the Secret Service.
#[derive(Clone, Copy, Debug, Default)]
pub struct OsKeychain;

/// The keychain service voff's entries are filed under.
pub const KEYCHAIN_SERVICE: &str = "voff";

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl SecretStore for OsKeychain {
    fn get(&self, account: &str) -> Result<Option<String>, String> {
        let entry = keyring::Entry::new(KEYCHAIN_SERVICE, account).map_err(keychain_error)?;
        match entry.get_password() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(keychain_error(error)),
        }
    }

    fn set(&self, account: &str, secret: &str) -> Result<(), String> {
        keyring::Entry::new(KEYCHAIN_SERVICE, account)
            .and_then(|entry| entry.set_password(secret))
            .map_err(keychain_error)
    }
}

/// The kind of a keychain failure; never the secret or the platform's
/// full message, which may echo attributes.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn keychain_error(error: keyring::Error) -> String {
    match error {
        keyring::Error::PlatformFailure(_) => "the platform keychain failed".into(),
        keyring::Error::NoStorageAccess(_) => "no access to the keychain".into(),
        keyring::Error::NoEntry => "no entry".into(),
        keyring::Error::BadEncoding(_) => "the stored value is not text".into(),
        keyring::Error::TooLong(..) => "the value is too long".into(),
        keyring::Error::Invalid(..) => "an invalid entry".into(),
        keyring::Error::Ambiguous(_) => "more than one entry matches".into(),
        _ => "an unknown keychain error".into(),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
impl SecretStore for OsKeychain {
    fn get(&self, _account: &str) -> Result<Option<String>, String> {
        Err("this platform has no supported keychain".into())
    }

    fn set(&self, _account: &str, _secret: &str) -> Result<(), String> {
        Err("this platform has no supported keychain".into())
    }
}

/// The keychain account of `reference` for this workspace's database, so
/// workspaces keep their own keys as they did in their databases.
#[must_use]
pub fn account(reference: &str, repository: &SqliteRepository) -> String {
    match repository.path() {
        Some(path) => {
            let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            format!("{reference} @ {}", path.display())
        }
        None => format!("{reference} @ memory"),
    }
}

async fn keychain_get(
    keychain: Arc<dyn SecretStore>,
    account: String,
) -> Result<Option<String>, String> {
    // Keychain calls block (and the Secret Service runs its own runtime).
    tokio::task::spawn_blocking(move || keychain.get(&account))
        .await
        .map_err(|_| "the keychain call stopped".to_string())?
}

async fn keychain_set(
    keychain: Arc<dyn SecretStore>,
    account: String,
    secret: String,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || keychain.set(&account, &secret))
        .await
        .map_err(|_| "the keychain call stopped".to_string())?
}

/// Resolve an environment override, then a value an older version left
/// in the database (it is there only while [`migrate`] could not verify
/// the keychain's copy), then the keychain.
///
/// # Errors
/// No non-empty value anywhere.
pub async fn resolve(
    reference: &str,
    repository: &SqliteRepository,
    keychain: Arc<dyn SecretStore>,
) -> Result<String, CredentialError> {
    if let Ok(secret) = std::env::var(reference)
        && !secret.trim().is_empty()
    {
        return Ok(secret);
    }
    if let Some(secret) = repository
        .credential(reference)
        .await?
        .filter(|secret| !secret.trim().is_empty())
    {
        return Ok(secret);
    }
    keychain_get(keychain, account(reference, repository))
        .await
        .ok()
        .flatten()
        .filter(|secret| !secret.trim().is_empty())
        .ok_or(CredentialError::Empty)
}

/// Write `secret` to the keychain and read it back. Nothing is written to
/// the database; a copy an older version left there is removed once the
/// keychain holds the value.
///
/// # Errors
/// The secret is empty, or the keychain cannot keep it.
pub async fn store(
    reference: &str,
    secret: &str,
    repository: &SqliteRepository,
    keychain: Arc<dyn SecretStore>,
) -> Result<(), CredentialError> {
    if secret.trim().is_empty() {
        return Err(CredentialError::Empty);
    }
    keep_verified(reference, secret, repository, keychain).await?;
    if repository.credential(reference).await?.is_some() {
        repository.forget_credential(reference).await?;
    }
    Ok(())
}

async fn keep_verified(
    reference: &str,
    secret: &str,
    repository: &SqliteRepository,
    keychain: Arc<dyn SecretStore>,
) -> Result<(), CredentialError> {
    let account = account(reference, repository);
    keychain_set(Arc::clone(&keychain), account.clone(), secret.to_owned())
        .await
        .map_err(CredentialError::Keychain)?;
    match keychain_get(keychain, account).await {
        Ok(Some(read)) if read == secret => Ok(()),
        Ok(_) => Err(CredentialError::Mismatch),
        Err(error) => Err(CredentialError::Keychain(error)),
    }
}

/// What [`migrate`] did, by reference; never the secrets.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Migration {
    /// Now only in the keychain.
    pub moved: Vec<String>,
    /// Still in the database, with why.
    pub kept: Vec<(String, String)>,
}

impl Migration {
    /// A notice for the user when something could not be moved.
    #[must_use]
    pub fn notice(&self) -> Option<String> {
        (!self.kept.is_empty()).then(|| {
            let kept = self
                .kept
                .iter()
                .map(|(reference, why)| format!("{reference} ({why})"))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "Provider keys still in the workspace database: {kept}. They could not be moved to the system keychain and were left where they are; voff tries again at the next start."
            )
        })
    }
}

/// Move every credential an older version left in the database to the
/// keychain: write it, read it back, and delete it from the database only
/// if the keychain returned the same value. A credential that cannot be
/// moved stays in the database.
///
/// # Errors
/// The database cannot be read.
pub async fn migrate(
    repository: &SqliteRepository,
    keychain: Arc<dyn SecretStore>,
) -> Result<Migration, CredentialError> {
    let mut migration = Migration::default();
    for reference in repository.credential_references().await? {
        let Some(secret) = repository.credential(&reference).await? else {
            continue;
        };
        match keep_verified(&reference, &secret, repository, Arc::clone(&keychain)).await {
            Ok(()) => match repository.forget_credential(&reference).await {
                Ok(()) => migration.moved.push(reference),
                Err(error) => migration.kept.push((reference, error.to_string())),
            },
            Err(error) => migration.kept.push((reference, error.to_string())),
        }
    }
    Ok(migration)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// A keychain in memory: `broken` refuses writes, `garbled` returns
    /// another value than was written.
    #[derive(Default)]
    struct FakeKeychain {
        entries: Mutex<HashMap<String, String>>,
        broken: bool,
        garbled: bool,
        /// Accounts starting with this are refused.
        refuses: Option<&'static str>,
    }

    impl SecretStore for FakeKeychain {
        fn get(&self, account: &str) -> Result<Option<String>, String> {
            let value = self.entries.lock().unwrap().get(account).cloned();
            Ok(if self.garbled {
                value.map(|value| format!("{value}-garbled"))
            } else {
                value
            })
        }

        fn set(&self, account: &str, secret: &str) -> Result<(), String> {
            if self.broken
                || self
                    .refuses
                    .is_some_and(|prefix| account.starts_with(prefix))
            {
                return Err("no access to the keychain".into());
            }
            self.entries
                .lock()
                .unwrap()
                .insert(account.into(), secret.into());
            Ok(())
        }
    }

    const SECRET: &str = "sk-test-0123456789-not-real";

    /// Every byte of the database's files.
    fn database_bytes(dir: &std::path::Path) -> Vec<u8> {
        let mut bytes = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            bytes.extend(std::fs::read(entry.unwrap().path()).unwrap());
        }
        bytes
    }

    fn holds(bytes: &[u8], needle: &str) -> bool {
        bytes
            .windows(needle.len())
            .any(|window| window == needle.as_bytes())
    }

    async fn legacy_database(dir: &std::path::Path) -> SqliteRepository {
        // An older version saved a key, closed (its log went into the
        // database file), and later replaced it.
        let path = dir.join("voff.db");
        {
            let repository = SqliteRepository::open(&path).await.unwrap();
            repository
                .save_credential("ANTHROPIC_API_KEY", "sk-test-older-not-real")
                .await
                .unwrap();
            repository.close().await.unwrap();
        }
        let repository = SqliteRepository::open(&path).await.unwrap();
        repository
            .save_credential("ANTHROPIC_API_KEY", SECRET)
            .await
            .unwrap();
        repository
    }

    #[tokio::test]
    async fn migration_moves_a_secret_and_leaves_none_in_the_database_files() {
        let dir = tempfile::tempdir().unwrap();
        let repository = legacy_database(dir.path()).await;
        assert!(holds(&database_bytes(dir.path()), SECRET));
        assert!(holds(&database_bytes(dir.path()), "sk-test-older-not-real"));
        let keychain = Arc::new(FakeKeychain::default());

        let migration = migrate(&repository, keychain.clone()).await.unwrap();

        assert_eq!(migration.moved, ["ANTHROPIC_API_KEY"]);
        assert!(migration.kept.is_empty());
        assert_eq!(migration.notice(), None);
        assert_eq!(
            keychain
                .entries
                .lock()
                .unwrap()
                .get(&account("ANTHROPIC_API_KEY", &repository))
                .map(String::as_str),
            Some(SECRET)
        );
        assert_eq!(
            repository.credential("ANTHROPIC_API_KEY").await.unwrap(),
            None
        );
        // No copy in the database, its log or a free page, the replaced
        // value included.
        let bytes = database_bytes(dir.path());
        assert!(!holds(&bytes, SECRET));
        // (The replaced value was in the database file before.)
        assert!(!holds(&bytes, "sk-test-older-not-real"));
        // It still resolves, from the keychain.
        assert_eq!(
            resolve("ANTHROPIC_API_KEY", &repository, keychain)
                .await
                .unwrap(),
            SECRET
        );
    }

    #[tokio::test]
    async fn a_moved_key_leaves_no_copy_beside_a_key_that_stays() {
        let dir = tempfile::tempdir().unwrap();
        let repository = legacy_database(dir.path()).await;
        repository
            .save_credential("OPENAI_API_KEY", "sk-test-stays-not-real")
            .await
            .unwrap();
        let keychain = Arc::new(FakeKeychain {
            refuses: Some("OPENAI_API_KEY"),
            ..FakeKeychain::default()
        });
        let migration = migrate(&repository, keychain).await.unwrap();
        assert_eq!(migration.moved, ["ANTHROPIC_API_KEY"]);
        assert_eq!(migration.kept.len(), 1);
        let bytes = database_bytes(dir.path());
        assert!(holds(&bytes, "sk-test-stays-not-real"));
        assert!(!holds(&bytes, SECRET));
        assert!(!holds(&bytes, "sk-test-older-not-real"));
    }

    #[tokio::test]
    async fn an_unusable_keychain_loses_nothing() {
        for keychain in [
            FakeKeychain {
                broken: true,
                ..FakeKeychain::default()
            },
            FakeKeychain {
                garbled: true,
                ..FakeKeychain::default()
            },
        ] {
            let dir = tempfile::tempdir().unwrap();
            let repository = legacy_database(dir.path()).await;
            let keychain = Arc::new(keychain);
            let migration = migrate(&repository, keychain.clone()).await.unwrap();
            assert!(migration.moved.is_empty());
            assert_eq!(migration.kept.len(), 1);
            let notice = migration.notice().unwrap();
            assert!(notice.contains("ANTHROPIC_API_KEY"), "{notice}");
            assert!(!notice.contains(SECRET), "{notice}");
            // The secret is where it was and still resolves.
            assert_eq!(
                repository
                    .credential("ANTHROPIC_API_KEY")
                    .await
                    .unwrap()
                    .as_deref(),
                Some(SECRET)
            );
            assert_eq!(
                resolve("ANTHROPIC_API_KEY", &repository, keychain)
                    .await
                    .unwrap(),
                SECRET
            );
        }
    }

    #[tokio::test]
    async fn a_new_key_goes_to_the_keychain_and_never_to_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let repository = SqliteRepository::open(&dir.path().join("voff.db"))
            .await
            .unwrap();
        let keychain = Arc::new(FakeKeychain::default());
        assert!(matches!(
            store("VOFF_TEST_TOKEN", "  ", &repository, keychain.clone()).await,
            Err(CredentialError::Empty)
        ));
        store("VOFF_TEST_TOKEN", SECRET, &repository, keychain.clone())
            .await
            .unwrap();
        assert_eq!(
            repository.credential("VOFF_TEST_TOKEN").await.unwrap(),
            None
        );
        assert!(!holds(&database_bytes(dir.path()), SECRET));
        assert_eq!(
            resolve("VOFF_TEST_TOKEN", &repository, keychain)
                .await
                .unwrap(),
            SECRET
        );

        // A keychain that refuses is an error, not a database write.
        let broken = Arc::new(FakeKeychain {
            broken: true,
            ..FakeKeychain::default()
        });
        let error = store("VOFF_TEST_TOKEN_2", SECRET, &repository, broken)
            .await
            .unwrap_err();
        assert!(matches!(error, CredentialError::Keychain(_)), "{error}");
        assert!(!error.to_string().contains(SECRET));
        assert_eq!(
            repository.credential("VOFF_TEST_TOKEN_2").await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn workspaces_keep_their_own_keys() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let a = SqliteRepository::open(&first.path().join("voff.db"))
            .await
            .unwrap();
        let b = SqliteRepository::open(&second.path().join("voff.db"))
            .await
            .unwrap();
        assert_ne!(account("KEY", &a), account("KEY", &b));
    }

    /// The real keychain: writes, reads back and leaves an entry under a
    /// test account. Run by hand: `cargo test -p voff --bin voff
    /// real_keychain -- --ignored`.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    #[ignore = "touches the user's keychain"]
    fn real_keychain_round_trip() {
        let account = format!("voff-test-{}", std::process::id());
        OsKeychain.set(&account, "voff-test-value").unwrap();
        assert_eq!(
            OsKeychain.get(&account).unwrap().as_deref(),
            Some("voff-test-value")
        );
        keyring::Entry::new(KEYCHAIN_SERVICE, &account)
            .unwrap()
            .delete_credential()
            .unwrap();
    }
}
