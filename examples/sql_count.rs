//! Time a warm COUNT(*) against the same query with a non-null key predicate.
use nutdb::{SqlEngine, SqlResult, Value};
use std::{fmt::Write, fs, hint::black_box, time::Instant};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("nutdb-count-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let mut sql = SqlEngine::open(dir.join("count.wal"))?;
    let mut batch = String::from("CREATE TABLE items (id INT PRIMARY KEY, note TEXT); BEGIN;");
    let note = "n".repeat(128);
    for id in 0..16384 {
        writeln!(
            batch,
            "INSERT INTO items (id, note) VALUES ({id}, '{note}');"
        )?;
    }
    batch.push_str("COMMIT;");
    sql.execute(&batch)?;
    for query in [
        "SELECT COUNT(*) FROM items;",
        "SELECT COUNT(*) FROM items WHERE id IS NOT NULL;",
    ] {
        let expected = sql.execute(query)?;
        assert!(matches!(&expected[0], SqlResult::Rows {rows, ..}
            if rows == &[vec![Value::Integer(16384)]]));
        let mut samples = Vec::new();
        for _ in 0..51 {
            let start = Instant::now();
            let result = black_box(sql.execute(query)?);
            samples.push(start.elapsed());
            assert_eq!(result, expected);
        }
        samples.sort_unstable();
        println!("{query} median {:?}", samples[25]);
    }
    drop(sql);
    fs::remove_dir_all(dir)?;
    Ok(())
}
