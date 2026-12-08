use crate::db::DbConnection;
use crate::models::{FolderGroup, FolderMetadata};
use tauri::State;

#[tauri::command]
pub async fn cmd_get_enriched_folders(
    db_pool: State<'_, DbConnection>,
) -> Result<Vec<FolderMetadata>, String> {
    let conn = db_pool.lock().map_err(|e| e.to_string())?;
    if let Err(error) = crate::commands::shared_channels::refresh_aliases(&conn) {
        log::warn!("Shared channel alias refresh failed; showing local folders anyway: {error}");
    }

    let query = "
        SELECT fm.channel_id, COALESCE(lc.name, fm.name) AS name,
               fm.username, fm.is_public, fm.display_order, fm.group_id,
               lc.role AS logical_role
        FROM folder_metadata fm
        LEFT JOIN logical_channels lc ON lc.backing_channel_id = fm.channel_id
        LEFT JOIN groups g ON fm.group_id = g.id
        LEFT JOIN shared_channel_views sv ON sv.channel_id = fm.channel_id
        LEFT JOIN shared_channel_views duplicate
               ON duplicate.storage_channel_id = fm.channel_id
              AND duplicate.deleted_at IS NULL
              AND duplicate.name = fm.name COLLATE NOCASE
        LEFT JOIN shared_channel_views earlier_duplicate
               ON sv.channel_id IS NOT NULL
              AND earlier_duplicate.storage_channel_id = sv.storage_channel_id
              AND earlier_duplicate.name = sv.name COLLATE NOCASE
              AND earlier_duplicate.deleted_at IS NULL
              AND earlier_duplicate.created_at < sv.created_at
        WHERE duplicate.channel_id IS NULL
          AND earlier_duplicate.channel_id IS NULL
          AND (sv.channel_id IS NULL OR
              (sv.deleted_at IS NULL AND EXISTS(
                  SELECT 1 FROM folder_metadata parent WHERE parent.channel_id = sv.storage_channel_id
              )))
        ORDER BY
            CASE WHEN fm.group_id IS NULL THEN 1 ELSE 0 END,
            g.display_order ASC,
            fm.display_order ASC
    ";

    let mut stmt = conn.prepare(query).map_err(|e| e.to_string())?;
    let mut folders = Vec::new();

    while let sqlite::State::Row = stmt.next().map_err(|e| e.to_string())? {
        let channel_id = stmt
            .read::<i64, _>("channel_id")
            .map_err(|e| e.to_string())?;
        let name = stmt.read::<String, _>("name").map_err(|e| e.to_string())?;
        let username = stmt.read::<Option<String>, _>("username").ok().flatten();
        let is_public = stmt
            .read::<i64, _>("is_public")
            .map_err(|e| e.to_string())?
            != 0;
        let display_order = stmt
            .read::<i64, _>("display_order")
            .map_err(|e| e.to_string())? as i32;
        let group_id = stmt
            .read::<Option<i64>, _>("group_id")
            .ok()
            .flatten()
            .map(|id| id as i32);
        let role = stmt
            .read::<Option<String>, _>("logical_role")
            .ok()
            .flatten();

        folders.push(FolderMetadata {
            id: channel_id,
            parent_id: None,
            name,
            username,
            is_public,
            group_id,
            display_order,
            role,
        });
    }

    Ok(folders)
}

#[tauri::command]
pub async fn cmd_update_folder_order(
    channel_id: i64,
    new_order: i32,
    db_pool: State<'_, DbConnection>,
) -> Result<(), String> {
    let conn = db_pool.lock().map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare("UPDATE folder_metadata SET display_order = ? WHERE channel_id = ?")
        .map_err(|e| e.to_string())?;
    stmt.bind((1, new_order as i64))
        .map_err(|e| e.to_string())?;
    stmt.bind((2, channel_id)).map_err(|e| e.to_string())?;
    stmt.next().map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn cmd_create_group(
    name: String,
    color_hex: String,
    db_pool: State<'_, DbConnection>,
) -> Result<i32, String> {
    let conn = db_pool.lock().map_err(|e| e.to_string())?;

    // Determine max display order to append new group
    let mut max_stmt = conn
        .prepare("SELECT MAX(display_order) FROM groups")
        .map_err(|e| e.to_string())?;
    let mut display_order = 0;
    if let sqlite::State::Row = max_stmt.next().map_err(|e| e.to_string())? {
        display_order = max_stmt
            .read::<Option<i64>, _>(0)
            .ok()
            .flatten()
            .unwrap_or(0)
            + 1;
    }

    let mut stmt = conn
        .prepare("INSERT INTO groups (name, color_hex, display_order) VALUES (?, ?, ?)")
        .map_err(|e| e.to_string())?;
    stmt.bind((1, name.as_str())).map_err(|e| e.to_string())?;
    stmt.bind((2, color_hex.as_str()))
        .map_err(|e| e.to_string())?;
    stmt.bind((3, display_order)).map_err(|e| e.to_string())?;
    stmt.next().map_err(|e| e.to_string())?;

    // Get last insert rowid
    let mut rowid_stmt = conn
        .prepare("SELECT last_insert_rowid()")
        .map_err(|e| e.to_string())?;
    let mut last_id = 0;
    if let sqlite::State::Row = rowid_stmt.next().map_err(|e| e.to_string())? {
        last_id = rowid_stmt.read::<i64, _>(0).map_err(|e| e.to_string())? as i32;
    }

    Ok(last_id)
}

#[tauri::command]
pub async fn cmd_update_group(
    group_id: i32,
    name: String,
    color_hex: String,
    db_pool: State<'_, DbConnection>,
) -> Result<(), String> {
    let conn = db_pool.lock().map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare("UPDATE groups SET name = ?, color_hex = ? WHERE id = ?")
        .map_err(|e| e.to_string())?;
    stmt.bind((1, name.as_str())).map_err(|e| e.to_string())?;
    stmt.bind((2, color_hex.as_str()))
        .map_err(|e| e.to_string())?;
    stmt.bind((3, group_id as i64)).map_err(|e| e.to_string())?;
    stmt.next().map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn cmd_delete_group(
    group_id: i32,
    db_pool: State<'_, DbConnection>,
) -> Result<(), String> {
    let conn = db_pool.lock().map_err(|e| e.to_string())?;

    // Delete group
    let mut stmt = conn
        .prepare("DELETE FROM groups WHERE id = ?")
        .map_err(|e| e.to_string())?;
    stmt.bind((1, group_id as i64)).map_err(|e| e.to_string())?;
    stmt.next().map_err(|e| e.to_string())?;

    // Foreign key with SET NULL will automatically set group_id to NULL in folder_metadata,
    // but we can also set it explicitly just in case.
    let mut update_stmt = conn
        .prepare("UPDATE folder_metadata SET group_id = NULL WHERE group_id = ?")
        .map_err(|e| e.to_string())?;
    update_stmt
        .bind((1, group_id as i64))
        .map_err(|e| e.to_string())?;
    update_stmt.next().map_err(|e| e.to_string())?;

    Ok(())
}

#[tauri::command]
pub async fn cmd_assign_folder_to_group(
    channel_id: i64,
    group_id: Option<i32>,
    db_pool: State<'_, DbConnection>,
) -> Result<(), String> {
    let conn = db_pool.lock().map_err(|e| e.to_string())?;

    let mut stmt = conn
        .prepare("UPDATE folder_metadata SET group_id = ? WHERE channel_id = ?")
        .map_err(|e| e.to_string())?;
    match group_id {
        Some(gid) => stmt.bind((1, gid as i64)).map_err(|e| e.to_string())?,
        None => stmt
            .bind::<(usize, Option<i64>)>((1, None))
            .map_err(|e| e.to_string())?,
    };
    stmt.bind((2, channel_id)).map_err(|e| e.to_string())?;
    stmt.next().map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn cmd_update_group_order(
    group_id: i32,
    new_order: i32,
    db_pool: State<'_, DbConnection>,
) -> Result<(), String> {
    let conn = db_pool.lock().map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare("UPDATE groups SET display_order = ? WHERE id = ?")
        .map_err(|e| e.to_string())?;
    stmt.bind((1, new_order as i64))
        .map_err(|e| e.to_string())?;
    stmt.bind((2, group_id as i64)).map_err(|e| e.to_string())?;
    stmt.next().map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn cmd_get_groups(db_pool: State<'_, DbConnection>) -> Result<Vec<FolderGroup>, String> {
    let conn = db_pool.lock().map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare("SELECT id, name, color_hex, display_order FROM groups ORDER BY display_order ASC")
        .map_err(|e| e.to_string())?;

    let mut groups = Vec::new();
    while let sqlite::State::Row = stmt.next().map_err(|e| e.to_string())? {
        let id = stmt.read::<i64, _>("id").map_err(|e| e.to_string())? as i32;
        let name = stmt.read::<String, _>("name").map_err(|e| e.to_string())?;
        let color_hex = stmt
            .read::<String, _>("color_hex")
            .map_err(|e| e.to_string())?;
        let display_order = stmt
            .read::<i64, _>("display_order")
            .map_err(|e| e.to_string())? as i32;

        groups.push(FolderGroup {
            id,
            name,
            color_hex,
            display_order,
        });
    }

    Ok(groups)
}

pub fn get_enriched_folders_internal(
    conn: &sqlite::Connection,
    raw_folders: Vec<FolderMetadata>,
) -> Result<Vec<FolderMetadata>, String> {
    // 1. Fetch local folder metadata plus the stable logical-channel name.
    // Telegram backing titles are storage implementation details; once a
    // logical channel exists they must never overwrite the user-facing name.
    let mut stmt = conn
        .prepare(
            "SELECT fm.channel_id, fm.display_order, fm.group_id,
                    lc.name AS logical_name, lc.role AS logical_role
             FROM folder_metadata fm
             LEFT JOIN logical_channels lc ON lc.backing_channel_id = fm.channel_id",
        )
        .map_err(|e| e.to_string())?;

    let mut local_map = std::collections::HashMap::new();
    while let sqlite::State::Row = stmt.next().map_err(|e| e.to_string())? {
        let channel_id = stmt
            .read::<i64, _>("channel_id")
            .map_err(|e| e.to_string())?;
        let display_order = stmt
            .read::<i64, _>("display_order")
            .map_err(|e| e.to_string())? as i32;
        let group_id = stmt
            .read::<Option<i64>, _>("group_id")
            .ok()
            .flatten()
            .map(|id| id as i32);
        let logical_name = stmt
            .read::<Option<String>, _>("logical_name")
            .ok()
            .flatten();
        let logical_role = stmt
            .read::<Option<String>, _>("logical_role")
            .ok()
            .flatten();
        local_map.insert(
            channel_id,
            (display_order, group_id, logical_name, logical_role),
        );
    }

    // 2. Perform merge & upsert
    let mut enriched = Vec::new();
    let mut max_order = local_map
        .values()
        .map(|(order, _, _, _)| *order)
        .max()
        .unwrap_or(0);

    for mut folder in raw_folders {
        let telegram_confirms_owner = folder.role.as_deref() == Some("owner");

        if let Some((order, group_id, logical_name, logical_role)) = local_map.get(&folder.id) {
            folder.display_order = *order;
            folder.group_id = *group_id;

            // Telegram's creator flag is authoritative enough to repair a stale
            // local member classification (for example after a fresh profile
            // rediscovers a channel that this account actually created).
            if telegram_confirms_owner {
                if logical_role.as_deref() != Some("owner") {
                    let mut role_stmt = conn
                        .prepare(
                            "UPDATE logical_channels SET role = 'owner' WHERE backing_channel_id = ?",
                        )
                        .map_err(|e| e.to_string())?;
                    role_stmt.bind((1, folder.id)).map_err(|e| e.to_string())?;
                    role_stmt.next().map_err(|e| e.to_string())?;
                }
                folder.role = Some("owner".to_string());
            } else {
                folder.role = logical_role.clone();
            }

            if let Some(logical_name) = logical_name {
                folder.name = logical_name.clone();
            }

            // Update transport-facing properties while keeping the logical
            // display name authoritative.
            let mut update_stmt = conn
                .prepare("UPDATE folder_metadata SET name = ?, username = ?, is_public = ? WHERE channel_id = ?")
                .map_err(|e| e.to_string())?;
            update_stmt
                .bind((1, folder.name.as_str()))
                .map_err(|e| e.to_string())?;
            update_stmt
                .bind((2, folder.username.as_deref()))
                .map_err(|e| e.to_string())?;
            update_stmt
                .bind((3, if folder.is_public { 1 } else { 0 }))
                .map_err(|e| e.to_string())?;
            update_stmt
                .bind((4, folder.id))
                .map_err(|e| e.to_string())?;
            update_stmt.next().map_err(|e| e.to_string())?;
        } else {
            max_order += 1;
            folder.display_order = max_order;
            folder.group_id = None;

            let mut insert_stmt = conn
                .prepare("INSERT INTO folder_metadata (channel_id, name, username, is_public, display_order, group_id) VALUES (?, ?, ?, ?, ?, NULL)")
                .map_err(|e| e.to_string())?;
            insert_stmt
                .bind((1, folder.id))
                .map_err(|e| e.to_string())?;
            insert_stmt
                .bind((2, folder.name.as_str()))
                .map_err(|e| e.to_string())?;
            insert_stmt
                .bind((3, folder.username.as_deref()))
                .map_err(|e| e.to_string())?;
            insert_stmt
                .bind((4, if folder.is_public { 1 } else { 0 }))
                .map_err(|e| e.to_string())?;
            insert_stmt
                .bind((5, max_order as i64))
                .map_err(|e| e.to_string())?;
            insert_stmt.next().map_err(|e| e.to_string())?;

            // A newly discovered channel is writable only when Telegram
            // explicitly confirms that this logged-in account is the creator.
            // Otherwise keep the conservative member/read-only classification.
            let discovered_role = if telegram_confirms_owner {
                "owner"
            } else {
                "member"
            };
            crate::commands::logical_channels::ensure_logical_channel(
                conn,
                folder.id,
                &folder.name,
                discovered_role,
            )?;
            folder.role = Some(discovered_role.to_string());
        }
        enriched.push(folder);
    }

    // 3. Prune folders that are no longer on Telegram
    let enriched_ids: std::collections::HashSet<i64> = enriched.iter().map(|f| f.id).collect();
    for id in local_map.keys() {
        if !enriched_ids.contains(id) {
            let mut delete_stmt = conn
                .prepare("DELETE FROM folder_metadata WHERE channel_id = ?")
                .map_err(|e| e.to_string())?;
            delete_stmt.bind((1, *id)).map_err(|e| e.to_string())?;
            delete_stmt.next().map_err(|e| e.to_string())?;
        }
    }

    // 4. Sort enriched folders by group display_order then folder display_order
    let mut group_order_map = std::collections::HashMap::new();
    let mut group_stmt = conn
        .prepare("SELECT id, display_order FROM groups")
        .map_err(|e| e.to_string())?;
    while let sqlite::State::Row = group_stmt.next().map_err(|e| e.to_string())? {
        let id = group_stmt.read::<i64, _>("id").map_err(|e| e.to_string())? as i32;
        let order = group_stmt
            .read::<i64, _>("display_order")
            .map_err(|e| e.to_string())? as i32;
        group_order_map.insert(id, order);
    }

    enriched.sort_by(|a, b| {
        let a_group_order = a
            .group_id
            .and_then(|id| group_order_map.get(&id).cloned())
            .unwrap_or(i32::MAX);
        let b_group_order = b
            .group_id
            .and_then(|id| group_order_map.get(&id).cloned())
            .unwrap_or(i32::MAX);

        match a_group_order.cmp(&b_group_order) {
            std::cmp::Ordering::Equal => match a.group_id.cmp(&b.group_id) {
                std::cmp::Ordering::Equal => a.display_order.cmp(&b.display_order),
                other => other,
            },
            other => other,
        }
    });

    Ok(enriched)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_db() -> sqlite::Connection {
        let conn = sqlite::open(":memory:").unwrap();
        conn.execute(
            "CREATE TABLE folder_metadata (
                channel_id INTEGER PRIMARY KEY,
                name TEXT NOT NULL,
                username TEXT,
                is_public INTEGER NOT NULL DEFAULT 0,
                display_order INTEGER NOT NULL DEFAULT 0,
                group_id INTEGER
            );
            CREATE TABLE logical_channels (
                logical_id TEXT PRIMARY KEY,
                backing_channel_id INTEGER NOT NULL UNIQUE,
                name TEXT NOT NULL,
                role TEXT NOT NULL,
                storage_version INTEGER NOT NULL,
                created_at INTEGER NOT NULL,
                joined_at INTEGER NOT NULL
            );
            CREATE TABLE groups (
                id INTEGER PRIMARY KEY,
                name TEXT NOT NULL,
                color_hex TEXT NOT NULL,
                display_order INTEGER NOT NULL
            );",
        )
        .unwrap();
        conn
    }

    fn row_count(conn: &sqlite::Connection, table: &str) -> i64 {
        let mut stmt = conn
            .prepare(format!("SELECT COUNT(*) FROM {table}"))
            .unwrap();
        assert!(matches!(stmt.next().unwrap(), sqlite::State::Row));
        stmt.read::<i64, _>(0).unwrap()
    }

    #[test]
    fn newly_discovered_channel_is_member_immediately() {
        let conn = test_db();
        let raw = FolderMetadata {
            id: 456,
            parent_id: None,
            name: "external [TR]".to_string(),
            username: None,
            is_public: false,
            group_id: None,
            display_order: 0,
            role: None,
        };

        let folders = get_enriched_folders_internal(&conn, vec![raw]).unwrap();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].role.as_deref(), Some("member"));

        let mut stmt = conn
            .prepare("SELECT role FROM logical_channels WHERE backing_channel_id = 456")
            .unwrap();
        assert!(matches!(stmt.next().unwrap(), sqlite::State::Row));
        assert_eq!(stmt.read::<String, _>(0).unwrap(), "member");
    }

    #[test]
    fn newly_discovered_creator_is_owner_immediately() {
        let conn = test_db();
        let raw = FolderMetadata {
            id: 457,
            parent_id: None,
            name: "owned [TR]".to_string(),
            username: None,
            is_public: false,
            group_id: None,
            display_order: 0,
            role: Some("owner".to_string()),
        };

        let folders = get_enriched_folders_internal(&conn, vec![raw]).unwrap();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].role.as_deref(), Some("owner"));

        let mut stmt = conn
            .prepare("SELECT role FROM logical_channels WHERE backing_channel_id = 457")
            .unwrap();
        assert!(matches!(stmt.next().unwrap(), sqlite::State::Row));
        assert_eq!(stmt.read::<String, _>(0).unwrap(), "owner");
    }

    #[test]
    fn telegram_creator_repairs_stale_member_role() {
        let conn = test_db();
        conn.execute(
            "INSERT INTO folder_metadata
             (channel_id, name, username, is_public, display_order, group_id)
             VALUES (458, 'owned', NULL, 0, 1, NULL);
             INSERT INTO logical_channels
             (logical_id, backing_channel_id, name, role, storage_version, created_at, joined_at)
             VALUES ('1123456789abcdef0123456789abcdef', 458, 'owned', 'member', 1, 1, 1);",
        )
        .unwrap();

        let raw = FolderMetadata {
            id: 458,
            parent_id: None,
            name: "owned [TR]".to_string(),
            username: None,
            is_public: false,
            group_id: None,
            display_order: 0,
            role: Some("owner".to_string()),
        };

        let folders = get_enriched_folders_internal(&conn, vec![raw]).unwrap();
        assert_eq!(folders[0].role.as_deref(), Some("owner"));

        let mut stmt = conn
            .prepare("SELECT role FROM logical_channels WHERE backing_channel_id = 458")
            .unwrap();
        assert!(matches!(stmt.next().unwrap(), sqlite::State::Row));
        assert_eq!(stmt.read::<String, _>(0).unwrap(), "owner");
    }

    #[test]
    fn revoked_or_left_channel_is_pruned_from_visible_folders() {
        let conn = test_db();
        conn.execute(
            "INSERT INTO folder_metadata
             (channel_id, name, username, is_public, display_order, group_id)
             VALUES (123, 'test', NULL, 0, 1, NULL);
             INSERT INTO logical_channels
             (logical_id, backing_channel_id, name, role, storage_version, created_at, joined_at)
             VALUES ('0123456789abcdef0123456789abcdef', 123, 'test', 'member', 2, 1, 1);",
        )
        .unwrap();

        let folders = get_enriched_folders_internal(&conn, Vec::new()).unwrap();
        assert!(folders.is_empty());
        assert_eq!(row_count(&conn, "folder_metadata"), 0);

        let mut stmt = conn
            .prepare("SELECT role FROM logical_channels WHERE backing_channel_id = 123")
            .unwrap();
        assert!(matches!(stmt.next().unwrap(), sqlite::State::Row));
        assert_eq!(stmt.read::<String, _>(0).unwrap(), "member");
    }
}
