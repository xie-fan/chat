//! 按服务器和用户分区。WebView 关闭后仍可记录新消息、确认发送及轮换凭据。
use super::{Account, Credentials};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{path::Path, sync::Mutex};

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
            .map_err(|e| e.to_string())?;
        let Some(blob) = blob else { return Ok(None) };
        let plain = protect(&blob, false)?;
        let auth: Credentials = serde_json::from_slice(&plain).map_err(|_| "无法恢复桌面会话")?;
        if auth.user["id"] != account.user_id {
            return Err("账号与本地凭据不匹配".into());
        }
        Ok(Some(auth))
    }

    pub fn save_login(
        &self,
        account: &Account,
        login: &str,
        credentials: &Credentials,
    ) -> Result<()> {
        let bytes = serde_json::to_vec(credentials).map_err(|e| e.to_string())?;
        let blob = protect(&bytes, true)?;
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
        let bytes = serde_json::to_vec(credentials).map_err(|e| e.to_string())?;
        let blob = protect(&bytes, true)?;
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
        let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(output.pbData.cast());
        Ok(bytes)
    }
}
