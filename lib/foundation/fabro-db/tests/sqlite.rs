//! The SQLite file: opening it, building its schema from the baseline, and
//! stamping a database the 21 sqlx migrations built instead of migrating it.

use std::path::{Path, PathBuf};

use sqlx::migrate::Migrator;
use sqlx::{Row as _, SqlitePool};

#[tokio::test]
async fn connect_creates_parent_directory_and_migrate_is_idempotent() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("nested").join("fabro.sqlite3");

    let database = fabro_db::Database::connect(&db_path).await?;
    database.migrate().await?;
    database.migrate().await?;
    database.health_check().await?;

    assert!(db_path.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        for path in [
            db_path.clone(),
            db_path.with_extension("sqlite3-wal"),
            db_path.with_extension("sqlite3-shm"),
        ] {
            assert_eq!(
                std::fs::metadata(&path)?.permissions().mode() & 0o777,
                0o600,
                "{} should be private",
                path.display()
            );
        }
    }
    assert_eq!(ledger(database.pool()).await?, [(
        2_026_091_803,
        "baseline".to_string()
    )]);

    let foreign_keys: i64 = sqlx::query("PRAGMA foreign_keys")
        .fetch_one(database.pool())
        .await?
        .get(0);
    assert_eq!(foreign_keys, 1);

    Ok(())
}

/// The baseline is the schema, statement for statement, that the 21 sqlx
/// migrations it replaces leave behind, so a fresh database and an upgraded
/// one are the same.
#[tokio::test]
async fn the_baseline_builds_the_schema_the_sqlx_migrations_built() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let from_sqlx = sqlx_migrated_database(&dir.path().join("sqlx.sqlite3")).await?;
    let from_baseline = fabro_db::Database::connect(dir.path().join("baseline.sqlite3")).await?;
    from_baseline.migrate().await?;

    let sqlx_schema = schema(from_sqlx.pool()).await?;
    let baseline_schema = schema(from_baseline.pool()).await?;
    let count = |kind: &str| {
        baseline_schema
            .iter()
            .filter(|object| object.kind == kind)
            .count()
    };
    assert_eq!(
        (count("table"), count("index"), count("trigger")),
        (18, 13, 2)
    );
    assert_eq!(baseline_schema, sqlx_schema);
    Ok(())
}

#[tokio::test]
async fn migrate_stamps_a_database_the_sqlx_migrations_built() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("fabro.sqlite3");
    let database = sqlx_migrated_database(&db_path).await?;
    sqlx::query(
        "INSERT INTO variables (name, value, created_at, updated_at) \
         VALUES ('KEPT', 'value', '2026-12-11T00:00:00Z', '2026-12-11T00:00:00Z')",
    )
    .execute(database.pool())
    .await?;
    sqlx::query(
        "UPDATE _sqlx_migrations SET installed_on = '2026-09-18 12:00:00' \
         WHERE version = 2026091803",
    )
    .execute(database.pool())
    .await?;
    let before = schema(database.pool()).await?;

    database.migrate().await?;
    database.migrate().await?;

    assert_eq!(schema(database.pool()).await?, before);
    assert_eq!(ledger(database.pool()).await?, [(
        2_026_091_803,
        "baseline".to_string()
    )]);
    let kept: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM variables WHERE name = 'KEPT'")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(kept, 1);
    assert!(!table_exists(database.pool(), "_fabro_sqlx_baseline").await?);
    // Processes stamping at once must all write the same ledger row, so it
    // records when sqlx finished, not when this process got there.
    let applied_at: String =
        sqlx::query_scalar("SELECT applied_at FROM _sqly_migrations WHERE namespace = 'fabro'")
            .fetch_one(database.pool())
            .await?;
    assert_eq!(applied_at, "2026-09-18 12:00:00");
    assert!(
        !fabro_db::pre_migration_snapshot_path(&db_path).exists(),
        "stamping changes no schema, so it takes no snapshot"
    );

    // sqlx's ledger stays whole, so the release before this one still boots.
    let sqlx_versions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations")
        .fetch_one(database.pool())
        .await?;
    assert_eq!(sqlx_versions, 21);
    sqlx_migrator().await?.run(database.pool()).await?;
    Ok(())
}

#[tokio::test]
async fn migrate_refuses_a_sqlx_ledger_that_does_not_match_the_baseline() -> anyhow::Result<()> {
    let releases = "from v0.370.0-nightly.0 through v0.447.0-nightly.0";
    for (case, damage, expected) in [
        (
            "missing the last migration",
            "DELETE FROM _sqlx_migrations WHERE version = 2026091803",
            vec!["(20 of 21 schema migrations applied)", releases],
        ),
        (
            "with a failed migration",
            "UPDATE _sqlx_migrations SET success = FALSE WHERE version = 2026082803",
            vec!["sqlx migration 2026082803 failed partway", releases],
        ),
        (
            "with a modified migration",
            "UPDATE _sqlx_migrations SET checksum = zeroblob(48) WHERE version = 2026082803",
            vec!["sqlx migrations [2026082803] from SQL that no Fabro release shipped"],
        ),
    ] {
        let dir = tempfile::tempdir()?;
        let database = sqlx_migrated_database(&dir.path().join("fabro.sqlite3")).await?;
        sqlx::query(damage).execute(database.pool()).await?;
        let before = schema(database.pool()).await?;

        let error = database
            .migrate()
            .await
            .expect_err("a database without the 21 shipped sqlx migrations must be refused");
        let rendered = format!("{error:#}");
        assert!(
            expected.iter().all(|part| rendered.contains(part)),
            "{case}: {rendered}"
        );
        assert_eq!(schema(database.pool()).await?, before, "{case}");
        assert!(
            !table_exists(database.pool(), "_sqly_migrations").await?,
            "{case}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn fresh_database_migrate_takes_no_snapshot() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db_path = dir.path().join("fabro.sqlite3");

    let database = fabro_db::Database::connect(&db_path).await?;
    database.migrate().await?;

    assert!(
        !fabro_db::pre_migration_snapshot_path(&db_path).exists(),
        "a fresh database has no pre-migration state worth snapshotting"
    );
    Ok(())
}

/// A database as the last sqlx-based release left it.
async fn sqlx_migrated_database(path: &Path) -> anyhow::Result<fabro_db::Database> {
    let database = fabro_db::Database::connect(path).await?;
    sqlx_migrator().await?.run(database.pool()).await?;
    Ok(database)
}

async fn sqlx_migrator() -> anyhow::Result<Migrator> {
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("sqlx-migrations");
    Ok(Migrator::new(directory).await?)
}

#[derive(Debug, PartialEq)]
struct SchemaObject {
    kind:  String,
    name:  String,
    table: String,
    sql:   Option<String>,
}

/// Every object in the database, with the statement SQLite keeps for it,
/// except the migration ledgers.
async fn schema(pool: &SqlitePool) -> anyhow::Result<Vec<SchemaObject>> {
    Ok(sqlx::query(
        "SELECT type, name, tbl_name, sql FROM sqlite_master \
         WHERE name NOT LIKE 'sqlite_%' \
           AND tbl_name NOT IN ('_sqlx_migrations', '_sqly_migrations') \
         ORDER BY type, name",
    )
    .fetch_all(pool)
    .await?
    .iter()
    .map(|row| SchemaObject {
        kind:  row.get("type"),
        name:  row.get("name"),
        table: row.get("tbl_name"),
        sql:   row.get("sql"),
    })
    .collect())
}

async fn ledger(pool: &SqlitePool) -> anyhow::Result<Vec<(i64, String)>> {
    Ok(sqlx::query_as(
        "SELECT version, description FROM _sqly_migrations \
         WHERE namespace = 'fabro' ORDER BY version",
    )
    .fetch_all(pool)
    .await?)
}

async fn table_exists(pool: &SqlitePool, table: &str) -> anyhow::Result<bool> {
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?")
            .bind(table)
            .fetch_one(pool)
            .await?;
    Ok(count == 1)
}

#[cfg(windows)]
#[tokio::test]
async fn windows_private_database_tree_covers_sidecars_and_snapshot() -> anyhow::Result<()> {
    use fabro_util::private_file;

    let root = tempfile::tempdir()?;
    let directory = root.path().join("db");
    let path = directory.join("fabro.sqlite3");
    let database = fabro_db::Database::connect(&path).await?;
    database.migrate().await?;
    assert!(private_file::is_private_tree(&directory)?);
    assert!(private_file::is_private(&path)?);
    for suffix in ["-wal", "-shm"] {
        let file = fabro_db::append_to_path(&path, suffix);
        assert!(private_file::is_private_child(&file)?, "{}", file.display());
    }
    let snapshot = fabro_db::pre_migration_snapshot_path(&path);
    fabro_db::write_snapshot_to_staging(database.pool(), &snapshot).await?;
    assert!(private_file::is_private(&snapshot)?);
    assert!(snapshot.metadata()?.len() > 0);
    let reopened = SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new().filename(&snapshot).read_only(true),
    )
    .await?;
    assert_eq!(ledger(&reopened).await?, ledger(database.pool()).await?);
    reopened.close().await;
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn reopening_a_database_preserves_contents_and_restricts_its_file() -> anyhow::Result<()> {
    use fabro_util::private_file;

    let root = tempfile::tempdir()?;
    let path = root.path().join("existing.sqlite3");
    let db = fabro_db::Database::connect(&path).await?;
    sqlx::query("CREATE TABLE retained AS SELECT 42 AS value").execute(db.pool()).await?;
    db.pool().close().await;
    drop(db);
    let broaden = std::process::Command::new("icacls")
        .arg(&path).args(["/grant", "*S-1-1-0:(R)"]).output()?;
    assert!(broaden.status.success());
    assert!(!private_file::is_private(&path)?);
    let db = fabro_db::Database::connect(&path).await?;
    assert!(private_file::is_private(&path)?);
    let value: i64 = sqlx::query_scalar("SELECT value FROM retained").fetch_one(db.pool()).await?;
    assert_eq!(value, 42);
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn managed_storage_protects_existing_directory_and_recreated_sidecars() -> anyhow::Result<()> {
    use fabro_util::private_file;

    let root = tempfile::tempdir()?;
    let storage = fabro_config::Storage::new(root.path());
    let path = storage.sqlite_path();
    let directory = path.parent().unwrap();
    std::fs::create_dir(directory)?;
    let backup = fabro_db::pre_migration_snapshot_path(&path);
    std::fs::write(&backup, b"old snapshot")?;
    let grant = std::process::Command::new("icacls")
        .arg(&backup).args(["/grant", "*S-1-1-0:(R)"]).output()?;
    assert!(grant.status.success());
    for _ in 0..2 {
        let db = fabro_db::Database::open(&storage).await?;
        db.health_check().await?;
        assert!(private_file::is_private_tree(directory)?);
        assert!(private_file::is_private(&path)?);
        assert!(private_file::is_private(&backup)?);
        assert_eq!(std::fs::read(&backup)?, b"old snapshot");
        for suffix in ["-wal", "-shm"] {
            let child = fabro_db::append_to_path(&path, suffix);
            assert!(private_file::is_private_child(&child)? || private_file::is_private(&child)?);
        }
        db.pool().close().await;
    }
    Ok(())
}

#[cfg(windows)]
#[tokio::test]
async fn concurrent_managed_reopens_preserve_private_sidecars() -> anyhow::Result<()> {
    use fabro_util::private_file;

    let root = tempfile::tempdir()?;
    let storage = fabro_config::Storage::new(root.path());
    let path = storage.sqlite_path();
    let db = fabro_db::Database::open(&storage).await?;
    db.pool().close().await;
    drop(db);

    // Overlap last-connection cleanup with another opener checking the DACL.
    let reopen = || async {
        for _ in 0..8 {
            let db = fabro_db::Database::open(&storage).await?;
            db.health_check().await?;
            db.pool().close().await;
        }
        Ok::<_, anyhow::Error>(())
    };
    tokio::try_join!(reopen(), reopen(), reopen())?;

    let db = fabro_db::Database::open(&storage).await?;
    db.health_check().await?;
    assert!(private_file::is_private(&path)?);
    for suffix in ["-wal", "-shm"] {
        let file = fabro_db::append_to_path(&path, suffix);
        assert!(private_file::is_private_child(&file)? || private_file::is_private(&file)?);
    }
    db.pool().close().await;
    Ok(())
}
