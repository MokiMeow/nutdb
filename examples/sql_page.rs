//! Reproducible page latency check. Run with cargo run --release --example sql_page.
use nutdb::{SqlEngine, SqlResult};
use std::{fmt::Write, fs, hint::black_box, time::Instant};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("nutdb-page-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let mut sql = SqlEngine::open(dir.join("page.wal"))?;
    let mut setup = String::from("CREATE TABLE items (id INT PRIMARY KEY, title TEXT); BEGIN;");
    for id in 0..16384 {
        writeln!(
            setup,
            "INSERT INTO items (id, title) VALUES ({id}, 'item {id}');"
        )?;
    }
    setup.push_str("COMMIT;");
    sql.execute(&setup)?;
    for offset in [0, 8192, 16364] {
        let query = format!("SELECT * FROM items LIMIT 20 OFFSET {offset};");
        let result = sql.execute(&query)?;
        assert!(matches!(&result[0], SqlResult::Rows {rows,..} if rows.len()==20));
        let mut times = Vec::new();
        for _ in 0..51 {
            let start = Instant::now();
            let page = black_box(sql.execute(&query)?);
            times.push(start.elapsed());
            assert_eq!(page, result);
        }
        times.sort_unstable();
        println!("offset {offset}: median {:?}", times[25]);
    }
    drop(sql);
    fs::remove_dir_all(dir)?;
    Ok(())
}
