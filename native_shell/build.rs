#[path = "src/store/schema.rs"]
mod schema;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=src/store/schema.rs");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
        && std::env::var("PROFILE").as_deref() == Ok("debug")
    {
        println!("cargo:rustc-link-arg-bin=hls-downloader-engine=/OPT:REF,ICF");
    }
    let path = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("first-run.db");
    if path.try_exists()? {
        std::fs::remove_file(&path)?;
    }
    // Build a clean, checkpointed database using the same SQLite and DDL as the engine.
    let mut db = rusqlite::Connection::open(path)?;
    db.execute_batch("PRAGMA journal_mode = WAL;")?;
    let tx = db.transaction()?;
    tx.execute_batch(schema::SCHEMA)?;
    tx.pragma_update(None, "user_version", schema::CURRENT_SCHEMA_VERSION)?;
    // Match the settings and first checkpoint produced by core_server::bootstrap_store.
    tx.execute(
        "INSERT INTO settings(key, value_json) VALUES
         ('legal_terms_accepted', 'true'), ('legal_terms_version', json_quote(?1))",
        [hls_protocol::LEGAL_TERMS_VERSION],
    )?;
    tx.execute("INSERT INTO event_checkpoints VALUES (1, 1)", [])?;
    tx.commit()?;
    db.close().map_err(|(_, error)| error)?;
    Ok(())
}
