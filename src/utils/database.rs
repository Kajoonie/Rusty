//! Provides functions for interacting with the application's SQLite database.
//! Handles initialization, table creation, and CRUD operations for user preferences,
//! guild settings (e.g., autoplay) and the per-guild song history.

use rusqlite::{Connection, Result as SqlResult, params};
use serenity::all::User;
use serenity::model::id::GuildId;
use std::sync::Once;

use crate::utils::ollama_client::OLLAMA_CLIENT;

/// The filename for the SQLite database.
pub const APPDATA_DB: &str = "application_data.db";
/// Ensures that database table creation logic runs only once.
static DB_INIT: Once = Once::new();

/// How many songs are kept in each guild's history. Older ones are deleted whenever a
/// new one is recorded.
#[cfg(feature = "music")]
pub const SONG_HISTORY_LIMIT: usize = 100;

/// Represents a user's preference settings stored in the database.
pub struct UserPreference {
    /// The Discord user ID.
    pub user_id: String,
    /// The user's Discord username (stored for convenience, may become outdated).
    pub username: String,
    /// The preferred AI model identifier for the user.
    pub model: String,
}

/// One song in a guild's history, as stored in the `song_history` table.
#[cfg(feature = "music")]
#[derive(Debug, Clone, PartialEq)]
pub struct SongHistoryEntry {
    /// The title of the song.
    pub title: String,
    /// The URL the song was played from, if known.
    pub url: Option<String>,
    /// The length of the song in seconds, if known.
    pub duration_secs: Option<u64>,
    /// The Discord user ID of whoever requested the song. `None` when no user did
    /// (e.g. autoplay).
    pub requester_id: Option<u64>,
    /// The requester's name when the song was requested (may become outdated), or a
    /// label such as "Autoplay".
    pub requester_name: Option<String>,
    /// When the song started playing, in seconds since the Unix epoch.
    pub played_at: i64,
}

/// Initializes the database by ensuring the necessary tables are created.
/// Uses `std::sync::Once` to guarantee table creation happens only once per application run.
pub fn init_db() -> SqlResult<()> {
    // Ensure the create_tables function is called only once.
    DB_INIT.call_once(|| {
        // Attempt to create tables.
        if let Err(e) = create_tables() {
            // Log errors during table creation.
            eprintln!("Failed to create database tables: {}", e);
        }
    });
    Ok(())
}

/// Creates the database tables (`user_preferences`, `autoplay_settings`, and with the
/// `music` feature `song_history`) if they don't exist.
fn create_tables() -> SqlResult<()> {
    // Open a connection to the database file.
    let conn = Connection::open(APPDATA_DB)?;

    // SQL to create the user_preferences table.
    conn.execute(
        "CREATE TABLE IF NOT EXISTS user_preferences (
            user_id TEXT PRIMARY KEY,
            username TEXT NOT NULL,
            model TEXT NOT NULL
        )",
        [],
    )?;

    // SQL to create the autoplay_settings table.
    conn.execute(
        "CREATE TABLE IF NOT EXISTS autoplay_settings (
            guild_id INTEGER PRIMARY KEY,
            enabled BOOLEAN NOT NULL
        )",
        [],
    )?;

    // Create the song_history table and its index.
    #[cfg(feature = "music")]
    create_song_history_table(&conn)?;

    Ok(())
}

/// Creates the `song_history` table and its index if they don't exist.
///
/// Rows are ordered by `id`, which only ever grows, so "newest first" does not depend
/// on the system clock. The index serves both the per-guild listing and the pruning.
#[cfg(feature = "music")]
fn create_song_history_table(conn: &Connection) -> SqlResult<()> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS song_history (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            guild_id INTEGER NOT NULL,
            title TEXT NOT NULL,
            url TEXT,
            duration_secs INTEGER,
            requester_id INTEGER,
            requester_name TEXT,
            played_at INTEGER NOT NULL
        )",
        [],
    )?;

    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_song_history_guild
            ON song_history (guild_id, id)",
        [],
    )?;

    Ok(())
}

/// Retrieves the preferred AI model for a given user.
///
/// 1. Attempts to query the `user_preferences` table.
/// 2. If a preference is found, returns it.
/// 3. If no preference is found or a database error occurs, falls back to the default model
///    obtained from the `OLLAMA_CLIENT`.
pub fn get_user_model(user: &User) -> Option<String> {
    // Try opening the database connection.
    if let Ok(conn) = Connection::open(APPDATA_DB) {
        if let Ok(mut statement) =
            // Prepare the SQL statement.
            conn.prepare("SELECT model FROM user_preferences WHERE user_id = ?1")
        {
            // Execute the query with the user ID.
            if let Ok(mut rows) = statement.query([user.id.to_string()]) {
                // Get the next (and only expected) row.
                if let Ok(Some(row)) = rows.next() {
                    // Try to get the 'model' column value.
                    if let Ok(model) = row.get(0) {
                        // Return the found model preference.
                        return model;
                    }
                }
            }
        }
    }

    // Fallback: If DB query fails or no preference exists, get the default model.
    OLLAMA_CLIENT.clone().get_default_model()
}

/// Inserts or replaces a user's preference settings in the database.
pub fn set_user_preference(pref: &UserPreference) -> SqlResult<()> {
    // Open database connection.
    let conn = Connection::open(APPDATA_DB)?;
    // Execute INSERT OR REPLACE statement.
    conn.execute(
        "INSERT OR REPLACE INTO user_preferences (user_id, username, model) VALUES (?1, ?2, ?3)",
        (&pref.user_id, &pref.username, &pref.model),
    )?;
    Ok(())
}

/// Inserts or replaces the autoplay setting for a specific guild.
pub fn set_autoplay_setting(guild_id: GuildId, enabled: bool) -> SqlResult<()> {
    // Open database connection.
    let conn = Connection::open(APPDATA_DB)?;
    // Execute INSERT OR REPLACE statement.
    conn.execute(
        "INSERT OR REPLACE INTO autoplay_settings (guild_id, enabled) VALUES (?1, ?2)",
        params![guild_id.get(), enabled],
    )?;
    Ok(())
}

/// Retrieves the autoplay setting for a specific guild.
/// Returns `false` (disabled) if the setting is not found or a database error occurs.
pub fn get_autoplay_setting(guild_id: GuildId) -> bool {
    // Try opening the database connection.
    if let Ok(conn) = Connection::open(APPDATA_DB) {
        if let Ok(mut statement) =
            // Prepare the SQL statement.
            conn.prepare("SELECT enabled FROM autoplay_settings WHERE guild_id = ?1")
        {
            // Execute the query with the guild ID.
            if let Ok(mut rows) = statement.query(params![guild_id.get()]) {
                // Get the next (and only expected) row.
                if let Ok(Some(row)) = rows.next() {
                    // Try to get the 'enabled' column value.
                    if let Ok(enabled) = row.get(0) {
                        // Return the found setting.
                        return enabled;
                    }
                }
            }
        }
    }

    // Default to false if DB query fails or no setting exists.
    false
}

/// Adds a song to a guild's history and deletes that guild's entries beyond the newest
/// [`SONG_HISTORY_LIMIT`].
#[cfg(feature = "music")]
pub fn record_song_played(guild_id: GuildId, entry: &SongHistoryEntry) -> SqlResult<()> {
    // Open database connection.
    let mut conn = Connection::open(APPDATA_DB)?;
    insert_song_history(&mut conn, guild_id, entry)
}

/// Retrieves a guild's song history, newest first. Holds at most [`SONG_HISTORY_LIMIT`]
/// entries.
#[cfg(feature = "music")]
pub fn get_song_history(guild_id: GuildId) -> SqlResult<Vec<SongHistoryEntry>> {
    // Open database connection.
    let conn = Connection::open(APPDATA_DB)?;
    select_song_history(&conn, guild_id)
}

/// Inserts a history entry for a guild and prunes that guild's oldest entries, on the
/// given connection. Both happen in one transaction, so the history is never left over
/// the limit and a failed prune does not leave a half-applied change.
#[cfg(feature = "music")]
fn insert_song_history(
    conn: &mut Connection,
    guild_id: GuildId,
    entry: &SongHistoryEntry,
) -> SqlResult<()> {
    let tx = conn.transaction()?;

    tx.execute(
        "INSERT INTO song_history
            (guild_id, title, url, duration_secs, requester_id, requester_name, played_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            guild_id.get(),
            entry.title,
            entry.url,
            entry.duration_secs,
            entry.requester_id,
            entry.requester_name,
            entry.played_at,
        ],
    )?;

    // Keep only this guild's newest entries.
    tx.execute(
        "DELETE FROM song_history
            WHERE guild_id = ?1
            AND id NOT IN (
                SELECT id FROM song_history WHERE guild_id = ?1 ORDER BY id DESC LIMIT ?2
            )",
        params![guild_id.get(), SONG_HISTORY_LIMIT],
    )?;

    tx.commit()
}

/// Reads a guild's history from the given connection, newest first.
#[cfg(feature = "music")]
fn select_song_history(conn: &Connection, guild_id: GuildId) -> SqlResult<Vec<SongHistoryEntry>> {
    let mut statement = conn.prepare(
        "SELECT title, url, duration_secs, requester_id, requester_name, played_at
            FROM song_history
            WHERE guild_id = ?1
            ORDER BY id DESC
            LIMIT ?2",
    )?;

    let rows = statement.query_map(params![guild_id.get(), SONG_HISTORY_LIMIT], |row| {
        Ok(SongHistoryEntry {
            title: row.get(0)?,
            url: row.get(1)?,
            duration_secs: row.get(2)?,
            requester_id: row.get(3)?,
            requester_name: row.get(4)?,
            played_at: row.get(5)?,
        })
    })?;

    rows.collect()
}

/// Module containing tests for the database utility functions.
#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{Connection, Error as SqliteError};
    use serenity::model::id::GuildId;

    /// Test helper: Creates an in-memory SQLite database and sets up the required tables.
    fn setup_db() -> Connection {
        // Open in-memory DB.
        let conn = Connection::open_in_memory().expect("Failed to open in-memory database");
        // Create user_preferences table.
        conn.execute(
            "CREATE TABLE user_preferences (
                user_id TEXT PRIMARY KEY,
                username TEXT NOT NULL,
                model TEXT NOT NULL
            )",
            [],
        )
        .expect("Failed to create user_preferences table");
        // Create autoplay_settings table.
        conn.execute(
            "CREATE TABLE autoplay_settings (
                guild_id INTEGER PRIMARY KEY,
                enabled BOOLEAN NOT NULL
            )",
            [],
        )
        .expect("Failed to create autoplay_settings table");
        // Create song_history table (with the same SQL the application uses).
        #[cfg(feature = "music")]
        create_song_history_table(&conn).expect("Failed to create song_history table");
        conn
    }

    /// Test helper: a history entry with every optional column filled in.
    #[cfg(feature = "music")]
    fn history_entry(title: &str, played_at: i64) -> SongHistoryEntry {
        SongHistoryEntry {
            title: title.to_string(),
            url: Some(format!("https://youtu.be/{title}")),
            duration_secs: Some(215),
            requester_id: Some(123456789012345678),
            requester_name: Some("testuser".to_string()),
            played_at,
        }
    }

    /// Tests setting a user preference and retrieving it.
    #[test]
    fn test_set_and_get_user_preference() {
        let conn = setup_db();
        let user_id = "123456789".to_string();
        let username = "testuser".to_string();
        let model = "test-model-v1".to_string();

        // Simulate setting the preference.
        conn.execute(
            "INSERT OR REPLACE INTO user_preferences (user_id, username, model) VALUES (?1, ?2, ?3)",
            params![&user_id, &username, &model],
        )
        .expect("Failed to insert user preference");

        // Simulate retrieving the preference.
        let mut stmt = conn
            .prepare("SELECT model FROM user_preferences WHERE user_id = ?1")
            .unwrap();
        let retrieved_model: Option<String> = stmt.query_row([&user_id], |row| row.get(0)).ok();

        assert_eq!(retrieved_model, Some(model));

        // Test replacing the preference.
        let new_model = "test-model-v2".to_string();
        conn.execute(
            "INSERT OR REPLACE INTO user_preferences (user_id, username, model) VALUES (?1, ?2, ?3)",
            params![&user_id, &username, &new_model], // Same user_id, new model
        )
        .expect("Failed to replace user preference");

        // Verify the replacement.
        let mut stmt_replace = conn
            .prepare("SELECT model FROM user_preferences WHERE user_id = ?1")
            .unwrap();
        let updated_model: Option<String> =
            stmt_replace.query_row([&user_id], |row| row.get(0)).ok();
        assert_eq!(updated_model, Some(new_model));
    }

    /// Tests retrieving a preference for a user that doesn't exist in the database.
    #[test]
    fn test_get_user_model_non_existent() {
        let conn = setup_db();
        let user_id = "987654321".to_string(); // An ID not inserted

        // Simulate query for non-existent user.
        let mut stmt = conn
            .prepare("SELECT model FROM user_preferences WHERE user_id = ?1")
            .unwrap();
        let retrieved_model_result: Result<String, SqliteError> =
            stmt.query_row([&user_id], |row| row.get(0));

        // Assert that the query returns a 'NoRows' error.
        assert!(retrieved_model_result.is_err());
        // Specifically, expect QueryReturnedNoRows
        assert!(matches!(
            retrieved_model_result.err().unwrap(),
            SqliteError::QueryReturnedNoRows
        ));
        // Note: The actual get_user_model function handles this error and returns a default.
        // This test verifies the database interaction part correctly identifies no record found.
    }

    /// Tests setting the autoplay setting for a guild (true and false) and retrieving it.
    #[test]
    fn test_set_and_get_autoplay_setting() {
        let conn = setup_db();
        let guild_id = GuildId::new(111222333);

        // Simulate setting autoplay to true.
        conn.execute(
            "INSERT OR REPLACE INTO autoplay_settings (guild_id, enabled) VALUES (?1, ?2)",
            params![guild_id.get(), true],
        )
        .expect("Failed to set autoplay to true");

        // Simulate retrieving the setting (should be true).
        let mut stmt_true = conn
            .prepare("SELECT enabled FROM autoplay_settings WHERE guild_id = ?1")
            .unwrap();
        let retrieved_setting_true: Option<bool> =
            stmt_true.query_row([guild_id.get()], |row| row.get(0)).ok();
        assert_eq!(retrieved_setting_true, Some(true));

        // Simulate setting autoplay to false (replacing previous).
        conn.execute(
            "INSERT OR REPLACE INTO autoplay_settings (guild_id, enabled) VALUES (?1, ?2)",
            params![guild_id.get(), false],
        )
        .expect("Failed to set autoplay to false");

        // Verify the replacement (should be false).
        let mut stmt_false = conn
            .prepare("SELECT enabled FROM autoplay_settings WHERE guild_id = ?1")
            .unwrap();
        let updated_setting: Option<bool> = stmt_false
            .query_row([guild_id.get()], |row| row.get(0))
            .ok();
        assert_eq!(updated_setting, Some(false));
    }

    /// Tests retrieving the autoplay setting for a guild that doesn't exist in the database.
    #[test]
    fn test_get_autoplay_setting_non_existent() {
        let conn = setup_db();
        let guild_id = GuildId::new(444555666); // An ID not inserted

        // Simulate query for non-existent guild.
        let mut stmt = conn
            .prepare("SELECT enabled FROM autoplay_settings WHERE guild_id = ?1")
            .unwrap();
        let retrieved_setting_result: Result<bool, SqliteError> =
            stmt.query_row([guild_id.get()], |row| row.get(0));

        // Assert that the query returns a 'NoRows' error.
        assert!(retrieved_setting_result.is_err());
        // Specifically, expect QueryReturnedNoRows
        assert!(matches!(
            retrieved_setting_result.err().unwrap(),
            SqliteError::QueryReturnedNoRows
        ));
        // Note: The actual get_autoplay_setting function handles this error and returns false.
        // This test verifies the database interaction part correctly identifies no record found.
    }

    /// Tests that recorded songs are read back newest first with every column intact.
    #[cfg(feature = "music")]
    #[test]
    fn test_song_history_insert_and_read_newest_first() {
        let mut conn = setup_db();
        let guild_id = GuildId::new(111222333);

        let first = history_entry("first", 1_700_000_000);
        // A track with nothing but a title, e.g. requested by nobody known.
        let second = SongHistoryEntry {
            title: "second".to_string(),
            url: None,
            duration_secs: None,
            requester_id: None,
            requester_name: None,
            played_at: 1_700_000_100,
        };
        let third = SongHistoryEntry {
            requester_id: None,
            requester_name: Some("Autoplay".to_string()),
            ..history_entry("third", 1_700_000_200)
        };

        for entry in [&first, &second, &third] {
            insert_song_history(&mut conn, guild_id, entry).expect("Failed to insert entry");
        }

        let history = select_song_history(&conn, guild_id).expect("Failed to read history");
        assert_eq!(history, vec![third, second, first]);
    }

    /// Tests that the newest entry comes first even when the clock went backwards.
    #[cfg(feature = "music")]
    #[test]
    fn test_song_history_order_ignores_played_at() {
        let mut conn = setup_db();
        let guild_id = GuildId::new(111222333);

        insert_song_history(&mut conn, guild_id, &history_entry("earlier", 2_000)).unwrap();
        insert_song_history(&mut conn, guild_id, &history_entry("later", 1_000)).unwrap();

        let history = select_song_history(&conn, guild_id).unwrap();
        let titles: Vec<&str> = history.iter().map(|e| e.title.as_str()).collect();
        assert_eq!(titles, ["later", "earlier"]);
    }

    /// Tests that a guild's history is capped at `SONG_HISTORY_LIMIT`, dropping the oldest.
    #[cfg(feature = "music")]
    #[test]
    fn test_song_history_prunes_oldest_beyond_limit() {
        let mut conn = setup_db();
        let guild_id = GuildId::new(111222333);
        let total = SONG_HISTORY_LIMIT + 5;

        for i in 0..total {
            insert_song_history(
                &mut conn,
                guild_id,
                &history_entry(&format!("song{i}"), i as i64),
            )
            .expect("Failed to insert entry");
        }

        let history = select_song_history(&conn, guild_id).expect("Failed to read history");
        assert_eq!(history.len(), SONG_HISTORY_LIMIT);
        // The newest is first and the five oldest (song0..song4) are gone.
        assert_eq!(history.first().unwrap().title, format!("song{}", total - 1));
        assert_eq!(history.last().unwrap().title, "song5");

        // The rows are deleted, not just hidden by the query's LIMIT.
        let stored: usize = conn
            .query_row("SELECT COUNT(*) FROM song_history", [], |row| row.get(0))
            .unwrap();
        assert_eq!(stored, SONG_HISTORY_LIMIT);
    }

    /// Tests that each guild has its own history and its own cap.
    #[cfg(feature = "music")]
    #[test]
    fn test_song_history_is_per_guild() {
        let mut conn = setup_db();
        let busy_guild = GuildId::new(111222333);
        let quiet_guild = GuildId::new(444555666);
        let empty_guild = GuildId::new(777888999);

        insert_song_history(&mut conn, quiet_guild, &history_entry("quiet", 1)).unwrap();
        // Filling one guild past the limit must not prune another guild's entries.
        for i in 0..SONG_HISTORY_LIMIT + 1 {
            insert_song_history(
                &mut conn,
                busy_guild,
                &history_entry(&format!("busy{i}"), 2),
            )
            .unwrap();
        }

        let quiet = select_song_history(&conn, quiet_guild).unwrap();
        assert_eq!(quiet, vec![history_entry("quiet", 1)]);

        let busy = select_song_history(&conn, busy_guild).unwrap();
        assert_eq!(busy.len(), SONG_HISTORY_LIMIT);
        assert!(busy.iter().all(|e| e.title.starts_with("busy")));

        assert!(select_song_history(&conn, empty_guild).unwrap().is_empty());
    }

    /// Tests that creating the table twice is harmless, as happens on every restart.
    #[cfg(feature = "music")]
    #[test]
    fn test_song_history_table_creation_is_idempotent() {
        let mut conn = setup_db();
        let guild_id = GuildId::new(111222333);

        insert_song_history(&mut conn, guild_id, &history_entry("kept", 1)).unwrap();
        create_song_history_table(&conn).expect("Second creation should succeed");

        assert_eq!(select_song_history(&conn, guild_id).unwrap().len(), 1);
    }

    // Note: Testing init_db() directly is complex due to std::sync::Once.
    // The setup_db helper effectively tests the table creation SQL.
    // Testing the actual public functions' interaction with the test DB is limited
    // because they hardcode the production DB path (APPDATA_DB).
    // These tests verify that the SQL logic used within those functions works correctly
    // against the expected schema in an isolated in-memory environment.
}
