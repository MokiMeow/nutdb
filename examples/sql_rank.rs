//! Compare ordered pages on a warm snapshot against a stable full sort.
use nutdb::{SqlEngine, SqlResult, Value};
use std::{fmt::Write, fs, hint::black_box, time::Instant};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("nutdb-rank-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let mut sql = SqlEngine::open(dir.join("rank.wal"))?;
    let mut setup =
        String::from("CREATE TABLE items (id INT PRIMARY KEY, score INT, note TEXT); BEGIN;");
    let note = "x".repeat(512);
    for id in 0..16384 {
        let score = (id * 197) % 997;
        writeln!(
            setup,
            "INSERT INTO items (id, score, note) VALUES ({id}, {score}, '{note}');"
        )?;
    }
    setup.push_str("COMMIT;");
    sql.execute(&setup)?;
    let base = "SELECT id, note FROM items ORDER BY score DESC";
    let reference = sql.execute(&format!("{base};"))?;
    let SqlResult::Rows { rows, .. } = &reference[0] else {
        return Err("expected sorted rows".into());
    };
    assert_eq!(rows.len(), 16384);
    assert_eq!(rows[0][1], Value::Text(note));
    for (limit, offset) in [(20, 0), (20, 8192), (16384, 0)] {
        let query = format!("{base} LIMIT {limit} OFFSET {offset};");
        let expected = &rows[offset..offset + limit];
        let mut samples = Vec::new();
        for i in 0..22 {
            let start = Instant::now();
            let page = black_box(sql.execute(&query)?);
            let elapsed = start.elapsed();
            assert!(matches!(&page[0], SqlResult::Rows { rows, .. } if rows == expected));
            if i > 0 {
                samples.push(elapsed);
            }
        }
        samples.sort_unstable();
        println!("limit {limit}, offset {offset}: median {:?}", samples[10]);
    }
    drop(sql);
    fs::remove_dir_all(dir)?;
    Ok(())
}
