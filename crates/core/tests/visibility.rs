//! Item visibility: one predicate, applied by every read path.

use localwayback_core::config::DatabaseConfig;
use localwayback_core::repos::items::{self, ItemFilter, NewItem};
use localwayback_core::repos::{collections, tags};
use localwayback_core::{Access, db, search};
use sqlx::AnyPool;

async fn pool() -> (tempfile::TempDir, AnyPool) {
    let dir = tempfile::tempdir().expect("tempdir");
    let pool = db::connect(&DatabaseConfig {
        url: format!("sqlite://{}", dir.path().join("t.db").display()),
        max_connections: 2,
    })
    .await
    .expect("connect");
    db::migrate(&pool).await.expect("migrate");
    (dir, pool)
}

struct Seed {
    public: String,
    private: String,
    embargo_future: String,
    embargo_past: String,
    unlisted: String,
    deleted: String,
}

/// Six items that all match the search term `needle`, share the tag
/// `topic:t` and sit in one collection.
async fn seed(pool: &AnyPool) -> (Seed, String) {
    let collection = collections::create(pool, "all", "All", None, None, "public")
        .await
        .expect("collection");
    let tag = tags::ensure(pool, "topic", "t").await.expect("tag");
    let now = localwayback_core::ids::now_ms();

    let mut ids = Vec::new();
    for (name, visibility) in [
        ("public", "public"),
        ("private", "private"),
        ("embargo_future", "public"),
        ("embargo_past", "public"),
        ("unlisted", "unlisted"),
        ("deleted", "public"),
    ] {
        let mut item = NewItem::new(format!("needle {name}"), "upload", "upload");
        item.visibility = visibility.to_string();
        item.size_bytes = Some(10);
        let id = items::insert(pool, &item).await.expect("insert");
        tags::attach_item(pool, &id, &tag).await.expect("tag item");
        collections::attach_item(pool, &id, &collection)
            .await
            .expect("collect");
        ids.push(id);
    }
    localwayback_core::db::query("UPDATE items SET embargo_until = ? WHERE id = ?")
        .bind(now + 3_600_000)
        .bind(&ids[2])
        .execute(pool)
        .await
        .expect("embargo future");
    localwayback_core::db::query("UPDATE items SET embargo_until = ? WHERE id = ?")
        .bind(now - 3_600_000)
        .bind(&ids[3])
        .execute(pool)
        .await
        .expect("embargo past");
    items::soft_delete(pool, &ids[5]).await.expect("delete");
    search::refresh_item(pool, &ids[0]).await.expect("fts");

    (
        Seed {
            public: ids[0].clone(),
            private: ids[1].clone(),
            embargo_future: ids[2].clone(),
            embargo_past: ids[3].clone(),
            unlisted: ids[4].clone(),
            deleted: ids[5].clone(),
        },
        collection,
    )
}

async fn readable(pool: &AnyPool, id: &str, access: Access) -> bool {
    items::get_visible(pool, id, access)
        .await
        .expect("get_visible")
        .is_some()
}

#[tokio::test]
async fn by_id_rules_for_a_public_caller() {
    let (_dir, pool) = pool().await;
    let seed = seed(&pool).await.0;
    let public = Access::PUBLIC;

    assert!(readable(&pool, &seed.public, public).await, "public item");
    assert!(
        !readable(&pool, &seed.private, public).await,
        "private is hidden"
    );
    assert!(
        !readable(&pool, &seed.embargo_future, public).await,
        "future embargo is hidden"
    );
    assert!(
        readable(&pool, &seed.embargo_past, public).await,
        "past embargo is visible"
    );
    assert!(
        readable(&pool, &seed.unlisted, public).await,
        "unlisted is readable by id"
    );
    assert!(
        !readable(&pool, &seed.deleted, public).await,
        "deleted is hidden"
    );
    assert!(!readable(&pool, "no-such-id", public).await);
}

#[tokio::test]
async fn admin_sees_private_and_embargoed_but_never_deleted() {
    let (_dir, pool) = pool().await;
    let seed = seed(&pool).await.0;
    let admin = Access::PRIVILEGED;

    for id in [
        &seed.public,
        &seed.private,
        &seed.embargo_future,
        &seed.embargo_past,
        &seed.unlisted,
    ] {
        assert!(readable(&pool, id, admin).await, "{id}");
    }
    assert!(!readable(&pool, &seed.deleted, admin).await);
}

#[tokio::test]
async fn listings_hide_unlisted_private_embargoed_and_deleted() {
    let (_dir, pool) = pool().await;
    let seed = seed(&pool).await.0;

    let page = items::list(&pool, &ItemFilter::default(), None, 50, Access::PUBLIC)
        .await
        .expect("list");
    let mut ids: Vec<&str> = page.items.iter().map(|item| item.id.as_str()).collect();
    ids.sort_unstable();
    let mut expected = vec![seed.public.as_str(), seed.embargo_past.as_str()];
    expected.sort_unstable();
    assert_eq!(ids, expected);

    let page = items::list(&pool, &ItemFilter::default(), None, 50, Access::PRIVILEGED)
        .await
        .expect("list admin");
    assert_eq!(page.items.len(), 5, "everything live, deleted still hidden");

    assert_eq!(
        items::count_visible(&pool, Access::PUBLIC).await.unwrap(),
        2
    );
    assert_eq!(
        items::count_visible(&pool, Access::PRIVILEGED)
            .await
            .unwrap(),
        5
    );
    let origins = items::count_by_origin_visible(&pool, Access::PUBLIC)
        .await
        .unwrap();
    assert_eq!(origins.iter().map(|o| o.count).sum::<i64>(), 2);
}

#[tokio::test]
async fn search_and_facets_follow_the_same_rule() {
    let (_dir, pool) = pool().await;
    let seed = seed(&pool).await.0;
    let filter = search::SearchFilter::default();

    let public = search::search(&pool, "needle", &filter, 50, 0, Access::PUBLIC)
        .await
        .expect("search");
    assert_eq!(public.total, 2);
    let ids: Vec<&str> = public.items.iter().map(|item| item.id.as_str()).collect();
    assert!(ids.contains(&seed.public.as_str()));
    assert!(ids.contains(&seed.embargo_past.as_str()));
    assert!(!ids.contains(&seed.private.as_str()));
    assert!(!ids.contains(&seed.unlisted.as_str()));

    let admin = search::search(&pool, "needle", &filter, 50, 0, Access::PRIVILEGED)
        .await
        .expect("search admin");
    assert_eq!(admin.total, 5);

    let facets = search::facets(&pool, "needle", Access::PUBLIC)
        .await
        .expect("facets");
    assert_eq!(facets.origins.iter().map(|f| f.count).sum::<i64>(), 2);
    assert_eq!(facets.tags.iter().map(|f| f.count).sum::<i64>(), 2);
    assert_eq!(facets.collections.iter().map(|f| f.count).sum::<i64>(), 2);
    let facets = search::facets(&pool, "needle", Access::PRIVILEGED)
        .await
        .expect("facets admin");
    assert_eq!(facets.tags.iter().map(|f| f.count).sum::<i64>(), 5);
}

#[tokio::test]
async fn tag_and_collection_views_do_not_leak_hidden_items() {
    let (_dir, pool) = pool().await;
    let (_, collection) = seed(&pool).await;

    assert_eq!(
        tags::item_count(&pool, "topic", "t", Access::PUBLIC)
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        tags::item_count(&pool, "topic", "t", Access::PRIVILEGED)
            .await
            .unwrap(),
        5
    );
    let public_tags = tags::list_with_counts(&pool, None, 50, Access::PUBLIC)
        .await
        .unwrap();
    assert_eq!(public_tags.len(), 1);
    assert_eq!(public_tags[0].count, 2);

    let summaries = collections::list_with_counts(&pool, Access::PUBLIC)
        .await
        .unwrap();
    assert_eq!(summaries[0].count, 2);
    assert_eq!(summaries[0].bytes, 20);
    assert_eq!(
        collections::item_count(&pool, &collection, Access::PUBLIC)
            .await
            .unwrap(),
        2
    );
    let in_collection = items::list_by_collection(&pool, &collection, 50, 0, Access::PUBLIC)
        .await
        .unwrap();
    assert_eq!(in_collection.len(), 2);
    let origins = items::count_by_origin_in_collection(&pool, &collection, Access::PUBLIC)
        .await
        .unwrap();
    assert_eq!(origins.iter().map(|o| o.count).sum::<i64>(), 2);
}

#[tokio::test]
async fn a_tag_only_on_hidden_items_is_absent_for_the_public() {
    let (_dir, pool) = pool().await;
    let mut item = NewItem::new("secret thing", "upload", "upload");
    item.visibility = "private".to_string();
    let id = items::insert(&pool, &item).await.expect("insert");
    tags::tag_item(&pool, &id, "codename:phoenix")
        .await
        .expect("tag");

    assert_eq!(
        tags::item_count(&pool, "codename", "phoenix", Access::PUBLIC)
            .await
            .unwrap(),
        0
    );
    let public_tags = tags::list_with_counts(&pool, None, 50, Access::PUBLIC)
        .await
        .unwrap();
    assert!(public_tags.is_empty(), "{public_tags:?}");
    let admin_tags = tags::list_with_counts(&pool, None, 50, Access::PRIVILEGED)
        .await
        .unwrap();
    assert_eq!(admin_tags.len(), 1);
}

#[tokio::test]
async fn blob_siblings_listing_respects_visibility() {
    let (_dir, pool) = pool().await;
    let (seed, _) = seed(&pool).await;
    // `find_by_blob_visible` needs a blob row to attach to.
    localwayback_core::db::query(
        "INSERT INTO blobs (blake3_hex, sha256_hex, size_bytes, created_at)
         VALUES ('b3', 's2', 10, 0)",
    )
    .execute(&pool)
    .await
    .expect("blob");
    localwayback_core::db::query("UPDATE items SET primary_blob_hash = 'b3' WHERE id IN (?, ?)")
        .bind(&seed.public)
        .bind(&seed.private)
        .execute(&pool)
        .await
        .expect("link");

    let public = items::find_by_blob_visible(&pool, "b3", Access::PUBLIC)
        .await
        .unwrap();
    assert_eq!(public.len(), 1);
    assert_eq!(public[0].id, seed.public);
    let admin = items::find_by_blob_visible(&pool, "b3", Access::PRIVILEGED)
        .await
        .unwrap();
    assert_eq!(admin.len(), 2);
}

#[tokio::test]
async fn sql_clause_and_row_predicate_agree() {
    let (_dir, pool) = pool().await;
    let now = localwayback_core::ids::now_ms();
    for visibility in ["public", "unlisted", "private"] {
        for embargo in [None, Some(now - 1_000), Some(now + 3_600_000)] {
            for deleted in [false, true] {
                let mut item = NewItem::new("row", "upload", "upload");
                item.visibility = visibility.to_string();
                let id = items::insert(&pool, &item).await.expect("insert");
                localwayback_core::db::query("UPDATE items SET embargo_until = ? WHERE id = ?")
                    .bind(embargo)
                    .bind(&id)
                    .execute(&pool)
                    .await
                    .expect("embargo");
                if deleted {
                    items::soft_delete(&pool, &id).await.expect("delete");
                }
                let record = items::get(&pool, &id).await.expect("get").expect("row");
                for access in [Access::PUBLIC, Access::PRIVILEGED] {
                    for listed in [false, true] {
                        let sql = format!(
                            "SELECT COUNT(*) FROM items WHERE id = ? AND {}",
                            access.item_clause_at("", listed, now)
                        );
                        let by_sql: i64 = localwayback_core::db::query_scalar(&sql)
                            .bind(&id)
                            .fetch_one(&pool)
                            .await
                            .expect("clause");
                        let by_row = if listed {
                            access.can_list(&record)
                        } else {
                            access.can_read(&record)
                        };
                        assert_eq!(
                            by_sql == 1,
                            by_row,
                            "{visibility} embargo={embargo:?} deleted={deleted} access={access:?} listed={listed}"
                        );
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn private_collection_is_hidden_from_public_lists() {
    let (_dir, pool) = pool().await;
    let id = collections::create(&pool, "secret", "Secret", None, None, "public")
        .await
        .expect("collection");
    localwayback_core::db::query("UPDATE collections SET visibility = 'private' WHERE id = ?")
        .bind(&id)
        .execute(&pool)
        .await
        .expect("visibility");

    let public = collections::list_with_counts(&pool, localwayback_core::Access::PUBLIC)
        .await
        .expect("public list");
    assert!(public.iter().all(|row| row.id != id));
    assert!(
        collections::get_visible_by_slug(&pool, "secret", localwayback_core::Access::PUBLIC)
            .await
            .expect("slug")
            .is_none()
    );

    let privileged = collections::list_with_counts(&pool, localwayback_core::Access::PRIVILEGED)
        .await
        .expect("privileged list");
    assert!(privileged.iter().any(|row| row.id == id));
    assert!(
        collections::get_visible_by_slug(&pool, "secret", localwayback_core::Access::PRIVILEGED)
            .await
            .expect("slug")
            .is_some()
    );
}

#[tokio::test]
async fn related_items_use_title_and_size_and_respect_visibility() {
    let (_dir, pool) = pool().await;
    let mut first = NewItem::new("Same Title", "upload", "upload");
    first.size_bytes = Some(42);
    let first_id = items::insert(&pool, &first).await.expect("first");
    let mut second = NewItem::new("same title", "upload", "upload");
    second.size_bytes = Some(42);
    let second_id = items::insert(&pool, &second).await.expect("second");
    let mut private = NewItem::new("same title", "upload", "upload");
    private.size_bytes = Some(42);
    private.visibility = "private".to_string();
    let private_id = items::insert(&pool, &private).await.expect("private");

    let related = items::find_related_visible(
        &pool,
        &first_id,
        "Same Title",
        Some(42),
        None,
        None,
        localwayback_core::Access::PUBLIC,
    )
    .await
    .expect("related");
    let ids: Vec<&str> = related.iter().map(|row| row.id.as_str()).collect();
    assert!(ids.contains(&second_id.as_str()));
    assert!(!ids.contains(&private_id.as_str()));
}
