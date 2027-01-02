//! 按服务器和用户分区。WebView 关闭后仍可记录新消息、确认发送及轮换凭据。
use super::{Account, Credentials};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{path::Path, sync::Mutex};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialsLoadError {
    Corrupted(String),
    Storage(String),
}

impl std::fmt::Display for CredentialsLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Corrupted(msg) | Self::Storage(msg) => f.write_str(msg),
        }
    }
}

pub(super) fn zeroize_bytes(bytes: &mut [u8]) {
    for byte in bytes.iter_mut() {
        // SAFETY: `byte` is a valid mutable reference to an initialized `u8`.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

pub(super) unsafe fn zeroize_string(text: &mut String) {
    // SAFETY: Overwriting every byte with 0 keeps UTF-8 valid before clearing length.
    zeroize_bytes(text.as_bytes_mut());
    text.clear();
}

pub struct Store(Mutex<Connection>);

type Result<T> = std::result::Result<T, String>;

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let db = Connection::open(path).map_err(|e| e.to_string())?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA cache_size=-1024;
             PRAGMA secure_delete=ON;
             CREATE TABLE IF NOT EXISTS session (
               account TEXT PRIMARY KEY, login TEXT, credentials BLOB, revoked TEXT, snapshot TEXT
             );
             CREATE TABLE IF NOT EXISTS outbox (
               account TEXT NOT NULL, id TEXT NOT NULL, payload TEXT NOT NULL,
               PRIMARY KEY (account, id)
             );",
        )
        .map_err(|e| e.to_string())?;
        Ok(Self(Mutex::new(db)))
    }

    pub fn clear(&self, account: &Account, login: &str) -> Result<()> {
        let key = account.key();
        let mut db = self.0.lock().unwrap();
        let tx = db.transaction().map_err(|e| e.to_string())?;
        let removed = tx
            .execute(
                "DELETE FROM session WHERE account=?1 AND login=?2",
                params![key, login],
            )
            .map_err(|e| e.to_string())?;
        if removed != 0 {
            tx.execute("DELETE FROM outbox WHERE account=?1", [&key])
                .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())
    }

    // 仅在同一轮登录内恢复凭据。新登录或改密时，即使账号相同也不能用旧 token 覆盖。
    pub fn restore(&self, account: &Account, login: &str) -> Result<Value> {
        self.0
            .lock()
            .unwrap()
            .query_row(
                "SELECT revoked,snapshot FROM session WHERE account=?1 AND login=?2",
                params![account.key(), login],
                |r| {
                    Ok(json!({
                        "revoked": r.get::<_,Option<String>>(0)?,
                        "snapshot": r.get::<_,Option<String>>(1)?,
                    }))
                },
            )
            .optional()
            .map(|r| r.unwrap_or(Value::Null))
            .map_err(|e| e.to_string())
    }

    pub fn credentials(&self, account: &Account, login: &str) -> Result<Option<Credentials>> {
        self.credentials_checked(account, login)
            .map_err(|e| e.to_string())
    }

    pub fn credentials_checked(
        &self,
        account: &Account,
        login: &str,
    ) -> std::result::Result<Option<Credentials>, CredentialsLoadError> {
        let blob: Option<Vec<u8>> = self
            .0
            .lock()
            .unwrap()
            .query_row(
                "SELECT credentials FROM session WHERE account=?1 AND login=?2 AND revoked IS NULL",
                params![account.key(), login],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| CredentialsLoadError::Storage(e.to_string()))?;
        let Some(blob) = blob else { return Ok(None) };
        let mut plain = match protect(&blob, false) {
            Ok(plain) if !plain.is_empty() => plain,
            Ok(_) => {
                self.revoke_corrupted(account, login)
                    .map_err(CredentialsLoadError::Storage)?;
                return Err(CredentialsLoadError::Corrupted("无法恢复桌面会话".into()));
            }
            Err(err) => {
                self.revoke_corrupted(account, login)
                    .map_err(CredentialsLoadError::Storage)?;
                return Err(CredentialsLoadError::Corrupted(err));
            }
        };
        let parsed = serde_json::from_slice::<Credentials>(&plain);
        zeroize_bytes(&mut plain);
        let auth = match parsed {
            Ok(auth) => auth,
            Err(_) => {
                self.revoke_corrupted(account, login)
                    .map_err(CredentialsLoadError::Storage)?;
                return Err(CredentialsLoadError::Corrupted("无法恢复桌面会话".into()));
            }
        };
        if auth.user["id"] != account.user_id {
            drop(auth);
            self.revoke_corrupted(account, login)
                .map_err(CredentialsLoadError::Storage)?;
            return Err(CredentialsLoadError::Corrupted("账号与本地凭据不匹配".into()));
        }
        Ok(Some(auth))
    }

    fn revoke_corrupted(&self, account: &Account, login: &str) -> Result<()> {
        self.0
            .lock()
            .unwrap()
            .execute(
                "UPDATE session SET revoked='credentials_corrupted', credentials=NULL, snapshot=NULL
                 WHERE account=?1 AND login=?2",
                params![account.key(), login],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn save_login(
        &self,
        account: &Account,
        login: &str,
        credentials: &Credentials,
    ) -> Result<()> {
        let mut bytes = serde_json::to_vec(credentials).map_err(|e| e.to_string())?;
        let blob = protect(&bytes, true);
        zeroize_bytes(&mut bytes);
        let blob = blob?;
        self.0
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO session(account,login,credentials) VALUES(?1,?2,?3)
             ON CONFLICT(account) DO UPDATE SET login=?2,credentials=?3,revoked=NULL",
                params![account.key(), login, blob],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn rotate(&self, account: &Account, login: &str, credentials: &Credentials) -> Result<()> {
        let mut bytes = serde_json::to_vec(credentials).map_err(|e| e.to_string())?;
        let blob = protect(&bytes, true);
        zeroize_bytes(&mut bytes);
        let blob = blob?;
        let changed = self
            .0
            .lock()
            .unwrap()
            .execute(
                "UPDATE session SET credentials=?3
             WHERE account=?1 AND login=?2 AND revoked IS NULL",
                params![account.key(), login, blob],
            )
            .map_err(|e| e.to_string())?;
        if changed == 0 {
            return Err("登录会话已切换".into());
        }
        Ok(())
    }

    pub fn revoke(&self, account: &Account, login: &str, reason: &str) -> Result<()> {
        let key = account.key();
        let mut db = self.0.lock().unwrap();
        let tx = db.transaction().map_err(|e| e.to_string())?;
        let count = tx
            .execute(
                "UPDATE session SET revoked=?3, credentials=NULL, snapshot=NULL
             WHERE account=?1 AND login=?2",
                params![key, login, reason],
            )
            .map_err(|e| e.to_string())?;
        if count > 0 {
            tx.execute("DELETE FROM outbox WHERE account=?1", [&key])
                .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())
    }

    pub fn save_snapshot(&self, account: &Account, login: &str, snapshot: &str) -> Result<()> {
        if snapshot.len() > 2 * 1024 * 1024 {
            return Err("本地快照过大".into());
        }
        self.0
            .lock()
            .unwrap()
            .execute(
                "UPDATE session SET snapshot=?2
                 WHERE account=?1 AND login=?3 AND revoked IS NULL AND snapshot IS NOT ?2",
                params![account.key(), snapshot, login],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn clear_snapshot(&self, account: &Account, login: &str) -> Result<()> {
        self.0
            .lock()
            .unwrap()
            .execute(
                "UPDATE session SET snapshot = NULL WHERE account=?1 AND login=?2",
                params![account.key(), login],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn snapshot(&self, account: &Account) -> Option<Value> {
        let text: String = self
            .0
            .lock()
            .unwrap()
            .query_row(
                "SELECT snapshot FROM session WHERE account=?1",
                [account.key()],
                |r| r.get(0),
            )
            .ok()?;
        serde_json::from_str(&text).ok()
    }

    pub fn pending(&self, account: &Account) -> Result<Vec<Value>> {
        let db = self.0.lock().unwrap();
        let mut stmt = db
            .prepare("SELECT payload FROM outbox WHERE account=?1 ORDER BY rowid")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([account.key()], |r| r.get::<_, String>(0))
            .map_err(|e| e.to_string())?;
        let mut items = Vec::new();
        for row in rows {
            let text = row.map_err(|e| e.to_string())?;
            let item = serde_json::from_str(&text).map_err(|e| e.to_string())?;
            items.push(item);
        }
        Ok(items)
    }

    pub fn save_item(&self, account: &Account, id: &str, item: &Value) -> Result<()> {
        self.0
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO outbox(account,id,payload) VALUES(?1,?2,?3)
             ON CONFLICT(account,id) DO UPDATE SET payload=?3",
                params![account.key(), id, item.to_string()],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn remove_item(&self, account: &Account, id: &str) -> Result<()> {
        self.0
            .lock()
            .unwrap()
            .execute(
                "DELETE FROM outbox WHERE account=?1 AND id=?2",
                params![account.key(), id],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[cfg(test)]
impl Store {
    pub(super) fn corrupt_credentials_for_test(&self, account: &Account, login: &str) {
        self.0
            .lock()
            .unwrap()
            .execute(
                "UPDATE session SET credentials=?3 WHERE account=?1 AND login=?2",
                params![account.key(), login, b"corrupted-dpapi".as_slice()],
            )
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_login_and_queue_lifetimes_are_independent() {
        let db = Store::open(Path::new(":memory:")).unwrap();
        let first = Account {
            server: "https://chat.invalid".into(),
            user_id: "a".into(),
        };
        let other = Account {
            server: "https://other.invalid".into(),
            ..first.clone()
        };
        let auth = Credentials {
            access: "access".into(),
            refresh: "refresh".into(),
            user: json!({"id":"a"}),
        };
        db.save_login(&first, "previous", &auth).unwrap();
        db.save_login(&other, "independent", &auth).unwrap();
        db.save_item(&first, "local", &json!({"clientMsgId":"local"}))
            .unwrap();
        db.save_item(&other, "local", &json!({"clientMsgId":"local"}))
            .unwrap();
        db.save_snapshot(&first, "previous", "{}").unwrap();
        db.save_login(&first, "new", &auth).unwrap();
        assert!(db.rotate(&first, "previous", &auth).is_err());
        db.revoke(&first, "previous", "disabled").unwrap();
        db.clear(&first, "previous").unwrap();
        assert!(db.credentials(&first, "previous").unwrap().is_none());
        assert_eq!(
            db.credentials(&first, "new").unwrap().unwrap().refresh,
            "refresh"
        );
        assert_eq!(db.pending(&first).unwrap().len(), 1);
        db.revoke(&first, "new", "session_revoked").unwrap();
        assert!(db.snapshot(&first).is_none());
        assert!(db.pending(&first).unwrap().is_empty());
        assert_eq!(db.pending(&other).unwrap().len(), 1);
        assert_eq!(
            db.restore(&first, "new").unwrap()["revoked"],
            "session_revoked"
        );
    }

    #[test]
    fn corrupted_credentials_revoke_without_storage_error_and_preserve_outbox() {
        let db = Store::open(Path::new(":memory:")).unwrap();
        let account = Account {
            server: "https://chat.invalid".into(),
            user_id: "user-1".into(),
        };
        let auth = Credentials {
            access: "access-1".into(),
            refresh: "refresh-1".into(),
            user: json!({"id": "user-1"}),
        };
        db.save_login(&account, "native:1", &auth).unwrap();
        db.save_snapshot(&account, "native:1", r#"{"messages":{}}"#)
            .unwrap();
        db.save_item(&account, "out-1", &json!({"clientMsgId": "out-1"}))
            .unwrap();

        // 1. 损坏的 DPAPI 密文
        {
            let conn = db.0.lock().unwrap();
            conn.execute(
                "UPDATE session SET credentials=?3 WHERE account=?1 AND login=?2",
                params![account.key(), "native:1", b"corrupted-dpapi".as_slice()],
            )
            .unwrap();
        }
        let Err(err) = db.credentials_checked(&account, "native:1") else {
            panic!("expected Corrupted error");
        };
        assert!(matches!(err, CredentialsLoadError::Corrupted(_)));
        let restored = db.restore(&account, "native:1").unwrap();
        assert_eq!(restored["revoked"], "credentials_corrupted");
        assert!(restored["snapshot"].is_null());
        assert_eq!(db.pending(&account).unwrap().len(), 1);

        // 2. 合法 DPAPI 包装的非法 JSON
        db.save_login(&account, "native:2", &auth).unwrap();
        {
            let bad_json = protect(b"{not-json", true).unwrap();
            let conn = db.0.lock().unwrap();
            conn.execute(
                "UPDATE session SET credentials=?3 WHERE account=?1 AND login=?2",
                params![account.key(), "native:2", bad_json],
            )
            .unwrap();
        }
        assert!(matches!(
            db.credentials_checked(&account, "native:2"),
            Err(CredentialsLoadError::Corrupted(_))
        ));
        assert_eq!(
            db.restore(&account, "native:2").unwrap()["revoked"],
            "credentials_corrupted"
        );

        // 3. 空明文（protect 空字节 round-trip）
        db.save_login(&account, "native:3", &auth).unwrap();
        {
            let empty = protect(b"", true).unwrap();
            assert!(protect(&empty, false).unwrap().is_empty());
            let conn = db.0.lock().unwrap();
            conn.execute(
                "UPDATE session SET credentials=?3 WHERE account=?1 AND login=?2",
                params![account.key(), "native:3", empty],
            )
            .unwrap();
        }
        assert!(matches!(
            db.credentials_checked(&account, "native:3"),
            Err(CredentialsLoadError::Corrupted(_))
        ));

        // 4. user_id 不匹配
        db.save_login(&account, "native:4", &auth).unwrap();
        {
            let wrong_user = Credentials {
                access: "a".into(),
                refresh: "r".into(),
                user: json!({"id": "other-user"}),
            };
            let blob = protect(&serde_json::to_vec(&wrong_user).unwrap(), true).unwrap();
            let conn = db.0.lock().unwrap();
            conn.execute(
                "UPDATE session SET credentials=?3 WHERE account=?1 AND login=?2",
                params![account.key(), "native:4", blob],
            )
            .unwrap();
        }
        assert!(matches!(
            db.credentials_checked(&account, "native:4"),
            Err(CredentialsLoadError::Corrupted(_))
        ));
    }

    #[test]
    fn storage_error_does_not_misclassify_as_corrupted() {
        let db = Store::open(Path::new(":memory:")).unwrap();
        let account = Account {
            server: "https://chat.invalid".into(),
            user_id: "user-1".into(),
        };
        db.0.lock()
            .unwrap()
            .execute("DROP TABLE session", [])
            .unwrap();
        let Err(err) = db.credentials_checked(&account, "native:1") else {
            panic!("expected Storage error");
        };
        assert!(matches!(err, CredentialsLoadError::Storage(_)));
    }

    #[test]
    fn clear_snapshot_preserves_credentials_and_outbox_and_busy_timeout_is_set() {
        let dir = tempfile::tempdir().unwrap();
        let db = Store::open(&dir.path().join("client.sqlite3")).unwrap();
        let busy_timeout: i64 = db
            .0
            .lock()
            .unwrap()
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .unwrap();
        assert!(busy_timeout >= 5000);

        let account = Account {
            server: "https://chat.invalid".into(),
            user_id: "user-1".into(),
        };
        let auth = Credentials {
            access: "access-1".into(),
            refresh: "refresh-1".into(),
            user: json!({"id": "user-1"}),
        };
        db.save_login(&account, "native:1", &auth).unwrap();
        db.save_snapshot(&account, "native:1", r#"{"recent":["c1"]}"#)
            .unwrap();
        db.save_item(&account, "pending-1", &json!({"clientMsgId": "pending-1"}))
            .unwrap();

        db.clear_snapshot(&account, "native:1").unwrap();
        assert!(db.snapshot(&account).is_none());
        let restored = db.restore(&account, "native:1").unwrap();
        assert!(restored["snapshot"].is_null());
        assert!(restored["revoked"].is_null());
        assert_eq!(
            db.credentials_checked(&account, "native:1")
                .unwrap()
                .unwrap()
                .access,
            "access-1"
        );
        assert_eq!(db.pending(&account).unwrap().len(), 1);
    }

    #[test]
    fn zeroize_helpers_wipe_sensitive_bytes() {
        let mut buf = b"secret-token".to_vec();
        zeroize_bytes(&mut buf);
        assert!(buf.iter().all(|&b| b == 0));

        let mut text = String::from("secret-refresh");
        unsafe {
            let ptr = text.as_ptr();
            let len = text.len();
            zeroize_string(&mut text);
            assert!(text.is_empty());
            let raw = std::slice::from_raw_parts(ptr, len);
            assert!(raw.iter().all(|&b| b == 0));
        }
    }
}

// DPAPI 只允许同一 Windows 用户解开刷新结果。输出缓冲由系统分配，拷贝后交还 LocalFree。
fn protect(data: &[u8], encrypt: bool) -> Result<Vec<u8>> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::Cryptography::{
            CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
        },
    };
    struct DpapiBuffer {
        ptr: *mut u8,
        len: usize,
        scrub: bool,
    }
    impl Drop for DpapiBuffer {
        fn drop(&mut self) {
            if !self.ptr.is_null() {
                if self.scrub && self.len > 0 {
                    // SAFETY: `ptr` is valid for `len` bytes until `LocalFree` below.
                    unsafe {
                        for i in 0..self.len {
                            std::ptr::write_volatile(self.ptr.add(i), 0);
                        }
                    }
                    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
                }
                unsafe {
                    LocalFree(self.ptr.cast());
                }
            }
        }
    }

    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len().try_into().map_err(|_| "凭据过长")?,
        pbData: data.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        let ok = if encrypt {
            CryptProtectData(
                &input,
                null(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                null_mut(),
                null(),
                null(),
                null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let len = output.cbData as usize;
        let guard = DpapiBuffer {
            ptr: output.pbData,
            len,
            scrub: !encrypt,
        };
        if len == 0 {
            return Ok(Vec::new());
        }
        if guard.ptr.is_null() {
            return Err("DPAPI 返回空指针".into());
        }
        Ok(std::slice::from_raw_parts(guard.ptr, len).to_vec())
    }
}
