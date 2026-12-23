//! The final Git trailer block is the only part of a message owned by GIV.
use super::{MetaStore, Oid};
use gix::objs::commit::MessageRef;

const KEY: &str = "Giv-Change-Id";

pub(crate) fn with_change_id(message: &str, id: &str) -> String {
    let message = message.trim_end();
    let parsed = MessageRef::from_bytes(message.as_bytes());
    let mut out = String::with_capacity(message.len() + KEY.len() + id.len() + 5);
    if let Some((raw, body)) = parsed
        .body
        .zip(parsed.body())
        .filter(|(_, body)| body.trailers().next().is_some())
    {
        // Keep unrelated trailers byte-for-byte, including folded values.
        let offset = message.len() - raw.len() + body.without_trailer().len();
        out.push_str(&message[..offset]);
        let mut dropping = false;
        for line in message[offset..].split_inclusive('\n') {
            if !line.starts_with([' ', '\t']) {
                dropping = line
                    .split_once(':')
                    .is_some_and(|(key, _)| key.trim_end().eq_ignore_ascii_case(KEY));
            }
            if !dropping {
                out.push_str(line);
            }
        }
        if !out.ends_with('\n') {
            out.push('\n');
        }
    } else {
        out.push_str(message);
        out.push_str("\n\n");
    }
    out.push_str(&format!("{KEY}: {id}\n"));
    out
}

fn trailer_id(message: &str) -> Option<String> {
    let body = MessageRef::from_bytes(message.as_bytes()).body()?;
    let mut ids = body.trailers().filter(|t| t.token.eq_ignore_ascii_case(KEY.as_bytes()));
    let value = ids.next()?.value.to_string();
    let hex = value.strip_prefix("chg_")?;
    (ids.next().is_none() && hex.len() == 16 && hex.bytes().all(|c| c.is_ascii_hexdigit())).then_some(value)
}

impl MetaStore {
    /// Old writers could leave a quoted or stale ID in the message. A revision
    /// is stronger evidence than a landing alias (no-op landings share a tip).
    pub(crate) fn change_id_for_commit(&self, oid: &Oid, message: &str) -> Option<String> {
        let trailer = trailer_id(message);
        let state = self.state.read().unwrap();
        let claimed = trailer.as_ref().and_then(|id| state.changes.get(id));
        let owns_revision = |ch: &super::Change| ch.revisions.iter().any(|r| r.commit_oid == *oid);
        if claimed.is_some_and(owns_revision) {
            return trailer;
        }
        let mut revisions = state.changes.values().filter(|ch| owns_revision(ch));
        if let Some(ch) = revisions.next() {
            return revisions.next().is_none().then(|| ch.id.clone());
        }
        let mut landed = state.changes.values().filter(|ch| ch.landed_oid == Some(*oid));
        if let Some(ch) = landed.next() {
            return landed.next().is_none().then(|| ch.id.clone());
        }
        // Imported and compacted commits may have no local record. Reject
        // claims for a known Change whose history points elsewhere.
        trailer.filter(|_| claimed.is_none())
    }
}
