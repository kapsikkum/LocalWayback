//! Who may see which item.
//!
//! One predicate, two spellings: [`Access::item_clause`] for SQL and
//! [`Access::can_read`] / [`Access::can_list`] for rows already in memory. The
//! tests keep them in step.
//!
//! * A caller is **privileged** (admin or curator, or anyone when
//!   `auth.enabled = false`) or **public**.
//! * Soft-deleted rows are never visible through the predicate.
//! * A public caller reads `public` and `unlisted` items whose embargo has
//!   passed. `private` items and embargoed items behave as if they did not
//!   exist.
//! * A public caller only *lists* `public` items. `unlisted` means "readable
//!   by ID, absent from listings, search, facets and counts".
//! * A privileged caller sees every live item regardless of visibility or
//!   embargo.

use crate::domain::UserRole;
use crate::ids::now_ms;
use crate::repos::items::ItemRecord;

/// The read capability a caller carries into the repositories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Access {
    privileged: bool,
}

impl Access {
    /// An anonymous, viewer or uploader caller.
    pub const PUBLIC: Self = Self { privileged: false };
    /// Operator, admin or curator; also background jobs.
    pub const PRIVILEGED: Self = Self { privileged: true };

    /// Map a user role to read access. Admins and curators see everything.
    pub const fn for_role(role: UserRole) -> Self {
        match role {
            UserRole::Admin | UserRole::Curator => Self::PRIVILEGED,
            UserRole::Uploader | UserRole::Viewer => Self::PUBLIC,
        }
    }

    pub const fn is_privileged(self) -> bool {
        self.privileged
    }

    /// SQL boolean expression over the `items` table (or alias) that is true
    /// for rows this caller may read by ID (`listed = false`) or may see in
    /// listings (`listed = true`). The expression never binds parameters; the
    /// clock is inlined as an integer.
    pub fn item_clause(self, alias: &str, listed: bool) -> String {
        self.item_clause_at(alias, listed, now_ms())
    }

    pub fn item_clause_at(self, alias: &str, listed: bool, now: i64) -> String {
        let p = if alias.is_empty() {
            String::new()
        } else {
            format!("{alias}.")
        };
        if self.privileged {
            return format!("{p}deleted_at IS NULL");
        }
        let visibility = if listed {
            format!("{p}visibility = 'public'")
        } else {
            format!("{p}visibility IN ('public', 'unlisted')")
        };
        format!(
            "({p}deleted_at IS NULL AND {visibility} \
             AND ({p}embargo_until IS NULL OR {p}embargo_until <= {now}))"
        )
    }

    /// SQL boolean expression over a `collections` table (or alias). A
    /// public caller never sees a collection marked `private`; privileged
    /// callers see every collection.
    pub fn collection_clause(self, alias: &str) -> String {
        if self.privileged {
            return "1 = 1".to_string();
        }
        let p = if alias.is_empty() {
            String::new()
        } else {
            format!("{alias}.")
        };
        format!("{p}visibility <> 'private'")
    }

    /// True when the live row is readable by ID. Ignores `deleted_at` so the
    /// takedown tombstone page can apply the same visibility rules.
    pub fn can_read_state(self, item: &ItemRecord) -> bool {
        self.can_read_state_at(item, now_ms())
    }

    pub fn can_read_state_at(self, item: &ItemRecord, now: i64) -> bool {
        if self.privileged {
            return true;
        }
        matches!(item.visibility.as_str(), "public" | "unlisted")
            && item.embargo_until.is_none_or(|until| until <= now)
    }

    /// Mirror of `item_clause(_, false)`.
    pub fn can_read(self, item: &ItemRecord) -> bool {
        item.deleted_at.is_none() && self.can_read_state(item)
    }

    /// Mirror of `item_clause(_, true)`.
    pub fn can_list(self, item: &ItemRecord) -> bool {
        item.deleted_at.is_none()
            && (self.privileged || item.visibility == "public")
            && self.can_read_state(item)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(visibility: &str, embargo: Option<i64>, deleted: Option<i64>) -> ItemRecord {
        ItemRecord {
            id: "x".to_string(),
            title: "t".to_string(),
            description: None,
            original_filename: None,
            primary_blob_hash: None,
            media_kind: None,
            mime: None,
            mime_claimed: None,
            size_bytes: None,
            source_type: "upload".to_string(),
            origin: "upload".to_string(),
            origin_verified: "not_checked".to_string(),
            source_ref: None,
            source_path: None,
            provenance_json: None,
            metadata_json: None,
            visibility: visibility.to_string(),
            embargo_until: embargo,
            pinned: crate::db::DbBool(false),
            version_of: None,
            created_at: 0,
            updated_at: 0,
            deleted_at: deleted,
            takedown_notice: None,
        }
    }

    #[test]
    fn public_caller_rules() {
        let now = 1_000;
        let public = Access::PUBLIC;
        assert!(public.can_read_state_at(&record("public", None, None), now));
        assert!(!public.can_read_state_at(&record("private", None, None), now));
        assert!(!public.can_read_state_at(&record("public", Some(now + 1), None), now));
        assert!(public.can_read_state_at(&record("public", Some(now), None), now));
        assert!(public.can_read_state_at(&record("unlisted", None, None), now));
        assert!(!public.can_read_state_at(&record("weird", None, None), now));
        assert!(!public.can_read(&record("public", None, Some(1))));
    }

    #[test]
    fn privileged_sees_private_and_embargoed_but_not_deleted() {
        let now = 1_000;
        let admin = Access::PRIVILEGED;
        assert!(admin.can_read_state_at(&record("private", Some(now + 10), None), now));
        assert!(admin.can_read(&record("private", Some(now + 10), None)));
        assert!(!admin.can_read(&record("public", None, Some(1))));
    }

    #[test]
    fn unlisted_is_readable_but_not_listed() {
        let unlisted = record("unlisted", None, None);
        assert!(Access::PUBLIC.can_read(&unlisted));
        assert!(!Access::PUBLIC.can_list(&unlisted));
        assert!(Access::PRIVILEGED.can_list(&unlisted));
    }

    #[test]
    fn clause_shapes() {
        let admin = Access::PRIVILEGED.item_clause_at("i", true, 5);
        assert_eq!(admin, "i.deleted_at IS NULL");
        let listed = Access::PUBLIC.item_clause_at("i", true, 5);
        assert!(listed.contains("i.visibility = 'public'"));
        assert!(listed.contains("i.embargo_until <= 5"));
        let by_id = Access::PUBLIC.item_clause_at("", false, 5);
        assert!(by_id.contains("visibility IN ('public', 'unlisted')"));
        assert!(!by_id.contains("i."));
    }

    #[test]
    fn roles_map_to_access() {
        assert!(Access::for_role(UserRole::Admin).is_privileged());
        assert!(Access::for_role(UserRole::Curator).is_privileged());
        assert!(!Access::for_role(UserRole::Uploader).is_privileged());
        assert!(!Access::for_role(UserRole::Viewer).is_privileged());
    }
}
