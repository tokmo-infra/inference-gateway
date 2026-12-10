//! The authority consumes the turn key before dispatch and records the
//! committed revision in the same transaction as the append.

use super::{Result, db_error, digest, is_hex, unavailable};
use crate::error::ApiError;
use http::HeaderMap;
use rusqlite::{Connection, Transaction, params};
use sha2::{Digest, Sha256};

const HEADER: &str = "idempotency-key";
const PARAM: &str = "Idempotency-Key";
const MAX_KEY: usize = 255;

pub(super) fn init(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS conversation_retries (
            conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
            digest TEXT NOT NULL,
            committed_revision INTEGER,
            PRIMARY KEY(conversation_id, digest)
        ) WITHOUT ROWID;",
    )
    .map_err(db_error)?;
    // Reject an experimental candidate schema before advertising capability.
    db.prepare("SELECT committed_revision FROM conversation_retries WHERE 0")
        .map_err(db_error)?;
    Ok(())
}

/// Hash a single, case-sensitive key of 1–255 visible ASCII bytes, with no commas.
/// Keep both the raw header and the fingerprint out of logs and upstream requests.
pub(crate) fn parse(headers: &HeaderMap) -> Result<Option<String>> {
    let mut headers = headers.get_all(HEADER).iter();
    let Some(value) = headers.next() else {
        return Ok(None);
    };
    let value = value.as_bytes();
    if headers.next().is_some()
        || !(1..=MAX_KEY).contains(&value.len())
        || !value.iter().all(|&b| b.is_ascii_graphic() && b != b',')
    {
        return Err(ApiError::invalid(
            PARAM,
            "Expected one Idempotency-Key with 1–255 visible ASCII characters and no commas.",
        ));
    }
    let mut hash = Sha256::new();
    hash.update(b"conversation-retry-header/v1\0");
    hash.update(value);
    Ok(Some(hex::encode(hash.finalize())))
}

pub(crate) fn tokmo_key(headers: &HeaderMap, required: bool) -> Result<Option<String>> {
    let valid = match headers.get(HEADER) {
        Some(value) => value.as_bytes().len() == 64 && value.as_bytes().iter()
            .all(|&b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        None => !required,
    };
    if !valid { return Err(ApiError::invalid(PARAM, "Expected one 64-character lowercase hexadecimal Idempotency-Key.")); }
    parse(headers)
}

fn scoped_digest(tx: &Transaction<'_>, id: &str, fingerprint: &str) -> Result<String> {
    if !is_hex(fingerprint, 64) {
        return Err(unavailable());
    }
    // The owner is the gateway's derived, verified principal, as stored on the
    // conversation. Use it as the HMAC key; the two message fields are framed
    // by the fixed 64-byte fingerprint suffix.
    let owner: String = tx
        .query_row("SELECT owner FROM conversations WHERE id=?", [id], |row| {
            row.get(0)
        })
        .map_err(db_error)?;
    let mut message = Vec::with_capacity(id.len() + fingerprint.len());
    message.extend_from_slice(id.as_bytes());
    message.extend_from_slice(fingerprint.as_bytes());
    Ok(digest(
        owner.as_bytes(),
        b"conversation-retry-record/v1",
        &message,
    ))
}

pub(super) fn already_committed() -> ApiError {
    ApiError {
        status: 409,
        code: "idempotency_conflict".into(),
        message: "This Idempotency-Key has already been used for a conversation operation."
            .into(),
        param: Some(PARAM.into()),
    }
}

pub(super) fn check(tx: &Transaction<'_>, id: &str, fingerprint: Option<&str>) -> Result<()> {
    let Some(fingerprint) = fingerprint else {
        return Ok(());
    };
    let digest = scoped_digest(tx, id, fingerprint)?;
    use rusqlite::OptionalExtension;
    let revision: Option<Option<i64>> = tx
        .query_row(
            "SELECT committed_revision FROM conversation_retries WHERE conversation_id=? AND digest=?",
            params![id, digest],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional().map_err(db_error)?;
    if let Some(revision) = revision {
        let mut error = already_committed();
        error.message = if revision.is_some() {
            "This conversation turn has already committed."
        } else {
            "This conversation turn was already admitted; no commit is recorded yet."
        }.into();
        return Err(error);
    }
    Ok(())
}

pub(super) fn commit(tx: &Transaction<'_>, id: &str, fingerprint: Option<&str>, revision: i64) -> Result<()> {
    let Some(fingerprint) = fingerprint else { return Err(unavailable()); };
    let digest = scoped_digest(tx, id, fingerprint)?;
    if tx.execute("UPDATE conversation_retries SET committed_revision=? WHERE conversation_id=? AND digest=? AND committed_revision IS NULL",
                  params![revision,id,digest]).map_err(db_error)? != 1 {
        return Err(unavailable());
    }
    Ok(())
}

pub(super) fn record(tx: &Transaction<'_>, id: &str, fingerprint: Option<&str>) -> Result<()> {
    let Some(fingerprint) = fingerprint else {
        return Ok(());
    };
    let digest = scoped_digest(tx, id, fingerprint)?;
    let inserted = tx
        .execute(
            "INSERT INTO conversation_retries(conversation_id,digest) VALUES(?,?)
             ON CONFLICT(conversation_id,digest) DO NOTHING",
            params![id, digest],
        )
        .map_err(db_error)?;
    if inserted == 0 {
        return Err(already_committed());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    fn key(value: &'static str) -> String {
        let mut headers = HeaderMap::new();
        headers.insert(HEADER, HeaderValue::from_static(value));
        parse(&headers).unwrap().unwrap()
    }

    fn db() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "PRAGMA foreign_keys=ON;
            CREATE TABLE conversations (id TEXT PRIMARY KEY, owner TEXT NOT NULL);
            INSERT INTO conversations VALUES('conv_a', 'owner_a'), ('conv_b', 'owner_a'),
                ('conv_c', 'owner_b');
            CREATE TABLE turns (id TEXT PRIMARY KEY);",
        )
        .unwrap();
        init(&db).unwrap();
        db
    }

    fn assert_committed(result: Result<()>) {
        let error = result.unwrap_err();
        assert_eq!(error.status, 409);
        assert_eq!(error.code, "idempotency_conflict");
        assert_eq!(error.param.as_deref(), Some(PARAM));
    }

    #[test]
    fn accepts_only_one_bounded_visible_ascii_key() {
        let mut headers = HeaderMap::new();
        assert_eq!(parse(&headers).unwrap(), None);
        let fingerprint = key("turn-Key");
        assert_ne!(fingerprint, key("turn-key"));
        assert!(is_hex(&fingerprint, 64));
        for invalid in [b"".as_slice(), b"turn,turn", b"two words", b"\xff"] {
            headers.insert(HEADER, HeaderValue::from_bytes(invalid).unwrap());
            assert_eq!(parse(&headers).unwrap_err().status, 400);
        }
        for size in [MAX_KEY, MAX_KEY + 1] {
            headers.insert(HEADER, HeaderValue::from_bytes(&vec![b'x'; size]).unwrap());
            assert_eq!(parse(&headers).is_ok(), size == MAX_KEY);
        }
        headers.insert(HEADER, HeaderValue::from_static("same"));
        headers.append(HEADER, HeaderValue::from_static("same"));
        assert_eq!(parse(&headers).unwrap_err().status, 400);
    }

    #[test]
    fn marker_rolls_back_with_append_and_blocks_duplicates_after_commit() {
        let mut db = db();
        let key = key("attempt");
        let key = Some(key.as_str());
        {
            let tx = db.transaction().unwrap();
            check(&tx, "conv_a", key).unwrap();
            record(&tx, "conv_a", key).unwrap();
            tx.execute("INSERT INTO turns VALUES('turn')", []).unwrap();
            tx.rollback().unwrap();
        }
        {
            let tx = db.transaction().unwrap();
            check(&tx, "conv_a", key).unwrap();
            record(&tx, "conv_a", key).unwrap();
            tx.execute("INSERT INTO turns VALUES('turn')", []).unwrap();
            tx.commit().unwrap();
        }
        let tx = db.transaction().unwrap();
        assert_committed(check(&tx, "conv_a", key));
        assert_committed(record(&tx, "conv_a", key));
        let turns: u32 = tx
            .query_row("SELECT count(*) FROM turns", [], |row| row.get(0))
            .unwrap();
        assert_eq!(turns, 1);
        check(&tx, "conv_a", None).unwrap();
        record(&tx, "conv_a", None).unwrap();
    }

    #[test]
    fn digests_are_scoped_and_cascade_with_the_conversation() {
        let mut db = db();
        let fingerprint = key("reused-key");
        let tx = db.transaction().unwrap();
        for id in ["conv_a", "conv_b", "conv_c"] {
            check(&tx, id, Some(&fingerprint)).unwrap();
            record(&tx, id, Some(&fingerprint)).unwrap();
        }
        let counts: (u32, u32) = tx
            .query_row(
                "SELECT count(DISTINCT digest),count(*) FILTER (WHERE digest=?) FROM conversation_retries",
                [&fingerprint],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(counts, (3, 0));
        tx.execute("DELETE FROM conversations WHERE id='conv_a'", [])
            .unwrap();
        let count: u32 = tx
            .query_row("SELECT count(*) FROM conversation_retries", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 2);
        assert_committed(check(&tx, "conv_b", Some(&fingerprint)));
        assert_committed(check(&tx, "conv_c", Some(&fingerprint)));
    }
}
