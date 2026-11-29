use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

use nutdb::{SqlEngine, SqlResult, Value};

struct TestWal(PathBuf);

impl Drop for TestWal {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[test]
fn index_join_reuses_matches_and_misses_inside_one_statement() {
    let path = TestWal(
        std::env::temp_dir().join(format!("nutdb-index-join-memo-{}.wal", std::process::id())),
    );
    let _ = fs::remove_file(&path.0);
    let mut sql = SqlEngine::open(&path.0).unwrap();
    let mut setup = String::from(
        "CREATE TABLE lhs (id INT PRIMARY KEY, target TEXT);
         CREATE TABLE rhs (target TEXT PRIMARY KEY, amount INT, payload TEXT);
         BEGIN;",
    );
    // Exercise both sides of the key budget. The repeated unmatched probes
    // and the large projected-away row exercise different memo entry costs.
    for key in 0..130 {
        writeln!(
            setup,
            "INSERT INTO lhs (id, target) VALUES ({key}, 'k{key:03}');"
        )
        .unwrap();
        writeln!(
            setup,
            "INSERT INTO lhs (id, target) VALUES ({}, 'k{key:03}');",
            key + 256
        )
        .unwrap();
        if key % 2 == 0 {
            writeln!(
                setup,
                "INSERT INTO rhs (target, amount) VALUES ('k{key:03}', {key});"
            )
            .unwrap();
        }
    }
    let large = "a".repeat(70 * 1024);
    writeln!(
        setup,
        "UPDATE rhs SET payload = '{large}' WHERE target = 'k000';"
    )
    .unwrap();
    setup.push_str("INSERT INTO lhs (id, target) VALUES (700, NULL); COMMIT;");
    sql.execute(&setup).unwrap();

    let query = "SELECT COUNT(*), COUNT(rhs.target), SUM(rhs.amount) AS total
                 FROM lhs LEFT JOIN rhs ON lhs.target = rhs.target;";
    let check = |sql: &mut SqlEngine, matches, sum| {
        let results = sql.execute(query).unwrap();
        let SqlResult::Rows { rows, .. } = &results[0] else {
            panic!("expected row output");
        };
        assert_eq!(
            rows.as_slice(),
            &[vec![
                Value::Integer(261),
                Value::Integer(matches),
                Value::Integer(sum)
            ]]
        );
    };
    check(&mut sql, 130, 8320);
    sql.execute(
        "BEGIN; SAVEPOINT before_overlay;
                 DELETE FROM rhs WHERE target = 'k000';
                 INSERT INTO rhs (target, amount) VALUES ('k001', 999);
                 UPDATE rhs SET amount = 555 WHERE target = 'k128';",
    )
    .unwrap();
    check(&mut sql, 130, 11172);
    sql.execute("ROLLBACK TO before_overlay; COMMIT;").unwrap();
    check(&mut sql, 130, 8320);
}
