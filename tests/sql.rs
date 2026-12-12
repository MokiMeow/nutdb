//! End-to-end SQL tests over the durable MVCC engine.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use nutdb::{SqlEngine, SqlResult, Value, Wal};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("nutdb-sql-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn wal(&self) -> PathBuf {
        self.0.join("sql.wal")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn rows(result: &SqlResult) -> (&[String], &[Vec<Value>]) {
    match result {
        SqlResult::Rows { columns, rows } => (columns, rows),
        other => panic!("expected rows, got {other:?}"),
    }
}

#[test]
fn legacy_sql_wal_accepts_portable_writes_and_reopens() {
    // The first 572 bytes came from Windows revision 36a564c. The rest were
    // written independently by Windows x86-64 and Linux AArch64.
    let reference = include_bytes!("fixtures/ledger-interchange.bin");
    let dir = TempDir::new("ledger-interchange");
    fs::write(dir.wal(), &reference[..572]).unwrap();
    let select = "SELECT id, balance, note FROM ledger ORDER BY id;";
    let text = |s: &str| Value::Text(s.into());
    let int = Value::Integer;
    // Each command in the interchange trace was a new CLI invocation.
    let execute = |sql: &str| SqlEngine::open(dir.wal()).unwrap().execute(sql).unwrap();
    let saved = execute(select);
    assert_eq!(
        rows(&saved[0]).1,
        &[
            vec![int(1), int(30), text("first")],
            vec![int(2), int(41), text("second")],
            vec![int(3), Value::Null, text("café")],
        ]
    );
    for statement in [
        "UPDATE ledger SET balance = 37 WHERE id = 1 RETURNING id, balance;",
        "INSERT INTO ledger (id,balance,note) VALUES (2,51,'unused') ON CONFLICT (id) DO UPDATE SET balance = excluded.balance RETURNING id,balance;",
        "DELETE FROM ledger WHERE id = 3 RETURNING id;",
        "INSERT INTO ledger (id,balance,note) VALUES (4,NULL,'東京') RETURNING id,note;",
    ] {
        execute(statement);
    }
    assert_eq!(fs::read(dir.wal()).unwrap().as_slice(), reference);

    let mut reopened = SqlEngine::open(dir.wal()).unwrap();
    let saved = reopened.execute(select).unwrap();
    assert_eq!(
        rows(&saved[0]).1,
        &[
            vec![int(1), int(37), text("first")],
            vec![int(2), int(51), text("second")],
            vec![int(4), Value::Null, text("東京")],
        ]
    );
    assert_eq!(fs::read(dir.wal()).unwrap().as_slice(), reference);
}

#[test]
fn standalone_reads_and_explain_leave_the_wal_unchanged() {
    let dir = TempDir::new("sql-snapshot-reads");
    let mut engine = SqlEngine::open(dir.wal()).unwrap();
    engine
        .execute(
            "CREATE TABLE t (id INT PRIMARY KEY, value INT);
         INSERT INTO t (id, value) VALUES (1, 7);",
        )
        .unwrap();
    let original = fs::read(dir.wal()).unwrap();

    let results = engine
        .execute(
            "SELECT value FROM t WHERE id = 1;
         EXPLAIN SELECT value FROM t WHERE id = 1;
         EXPLAIN UPDATE t SET value = 9 WHERE id = 1;",
        )
        .unwrap();
    assert_eq!(rows(&results[0]).1, &[vec![Value::Integer(7)]]);
    assert!(matches!(&results[1], SqlResult::Explain(plan) if plan.contains("IndexLookup")));
    assert!(matches!(&results[2], SqlResult::Explain(plan) if plan.contains("Update")));
    assert!(engine.execute("SELECT * FROM absent;").is_err());
    assert_eq!(fs::read(dir.wal()).unwrap(), original);
    drop(engine);

    let mut reopened = SqlEngine::open(dir.wal()).unwrap();
    let result = reopened
        .execute("SELECT value FROM t WHERE id = 1;")
        .unwrap();
    assert_eq!(rows(&result[0]).1, &[vec![Value::Integer(7)]]);
    assert_eq!(fs::read(dir.wal()).unwrap(), original);
}

#[test]
fn rejected_multirow_mutations_append_no_wal_records() {
    let dir = TempDir::new("mutation-preflight");
    let mut engine = SqlEngine::open(dir.wal()).unwrap();
    engine
        .execute(
            "CREATE TABLE t (id INT PRIMARY KEY, value TEXT);
             INSERT INTO t (id, value) VALUES (1, NULL);
             INSERT INTO t (id, value) VALUES (2, 'existing');
             BEGIN;
             INSERT INTO t (id, value) VALUES (3, 'prior work');
             SAVEPOINT retry;",
        )
        .unwrap();

    let before = Wal::replay(dir.wal()).unwrap().records;
    for (statement, message) in [
        (
            "UPDATE t SET id = 9 WHERE id <= 2;",
            "duplicate primary key",
        ),
        (
            "DELETE FROM t WHERE value IS NULL OR NOT value;",
            "NOT expects a boolean",
        ),
    ] {
        let error = engine.execute(statement).unwrap_err();
        assert!(error.to_string().contains(message), "{error}");
        assert_eq!(Wal::replay(dir.wal()).unwrap().records, before);
        assert_requires_rollback(&mut engine, "COMMIT;");
        engine.execute("ROLLBACK TO retry;").unwrap();
        assert_eq!(Wal::replay(dir.wal()).unwrap().records, before);
    }
    engine.execute("COMMIT;").unwrap();
    drop(engine);

    let mut reopened = SqlEngine::open(dir.wal()).unwrap();
    let selected = reopened.execute("SELECT id FROM t ORDER BY id;").unwrap();
    assert_eq!(
        rows(&selected[0]).1,
        &[1, 2, 3].map(|id| vec![Value::Integer(id)])
    );
}

#[test]
fn mutation_and_read_columns_are_resolved_on_empty_relations() {
    let dir = TempDir::new("empty-mutation-preflight");
    let mut engine = SqlEngine::open(dir.wal()).unwrap();
    engine
        .execute("CREATE TABLE t (id INT PRIMARY KEY, label TEXT);")
        .unwrap();
    for (statement, expected) in [
        ("UPDATE t SET missing = 5;", "unknown column"),
        ("UPDATE t SET label = 5;", "wrong column type"),
        (
            "UPDATE t SET label = 'x' WHERE missing IS NULL;",
            "unknown column",
        ),
        ("DELETE FROM t WHERE NOT missing;", "unknown column"),
        (
            "SELECT id FROM t WHERE missing IS NOT NULL;",
            "unknown column",
        ),
        (
            "EXPLAIN SELECT id FROM t WHERE missing IS NULL;",
            "unknown column",
        ),
    ] {
        let error = engine.execute(statement).unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }
    assert_eq!(
        engine
            .execute("UPDATE t SET label = 'x' WHERE id = 7; DELETE FROM t;")
            .unwrap(),
        [SqlResult::Affected(0), SqlResult::Affected(0)]
    );
}

#[test]
fn indexed_mutations_observe_private_deletes_and_inserts() {
    let dir = TempDir::new("indexed-mutations");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    sql.execute(
        "CREATE TABLE t (id INT PRIMARY KEY, score INT);
         INSERT INTO t (id, score) VALUES (1, 10);
         INSERT INTO t (id, score) VALUES (2, 20);",
    )
    .unwrap();
    let plans = sql
        .execute(
            "EXPLAIN UPDATE t SET score = 90 WHERE 1 = id;
             EXPLAIN DELETE FROM t WHERE id > 1;",
        )
        .unwrap();
    assert_eq!(
        plans,
        [
            SqlResult::Explain("IndexLookup(table=T, primary_key=1) -> Filter -> Update".into()),
            SqlResult::Explain("Scan(table=T) -> Filter -> Delete".into()),
        ]
    );
    let unchanged = sql.execute("SELECT score FROM t ORDER BY id;").unwrap();
    assert_eq!(
        rows(&unchanged[0]).1,
        &[vec![Value::Integer(10)], vec![Value::Integer(20)]]
    );
    let mutations = sql
        .execute(
            "BEGIN;
             DELETE FROM t WHERE 2 = id;
             UPDATE t SET score = 99 WHERE id = 2;
             INSERT INTO t (id, score) VALUES (2, 21);
             UPDATE t SET id = 3 WHERE id = 2;
             UPDATE t SET score = 30 WHERE 3 = id;
             DELETE FROM t WHERE id = NULL;
             UPDATE t SET score = 99 WHERE NULL = id;
             COMMIT;",
        )
        .unwrap();
    let affected: Vec<_> = mutations
        .iter()
        .filter_map(|result| match result {
            SqlResult::Affected(count) => Some(*count),
            _ => None,
        })
        .collect();
    assert_eq!(affected, [1, 0, 1, 1, 1, 0, 0]);
    drop(sql);
    let mut reopened = SqlEngine::open(dir.wal()).unwrap();
    let result = reopened.execute("SELECT * FROM t ORDER BY id;").unwrap();
    let int = Value::Integer;
    assert_eq!(
        rows(&result[0]).1,
        &[vec![int(1), int(10)], vec![int(3), int(30)]]
    );
}

#[test]
fn mutation_lookup_preserves_comparison_errors_only_on_visible_rows() {
    let dir = TempDir::new("mutation-lookup-types");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    sql.execute("CREATE TABLE t (id INT PRIMARY KEY);").unwrap();
    assert_eq!(
        sql.execute("DELETE FROM t WHERE id = 'wrong type';")
            .unwrap(),
        [SqlResult::Affected(0)]
    );
    sql.execute("INSERT INTO t (id) VALUES (1);").unwrap();
    let error = sql
        .execute("DELETE FROM t WHERE id = 'wrong type';")
        .unwrap_err();
    assert!(error.to_string().contains("cannot compare"), "{error}");
}

#[test]
fn upsert_resolves_against_pending_rows_and_survives_reopen() {
    let dir = TempDir::new("upsert-reopen");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    sql.execute(
        "CREATE TABLE t (id INT PRIMARY KEY, name TEXT, score INT, tag TEXT);
         INSERT INTO t (id, name, score, tag) VALUES (1, 'old', 5, 'preserved');
         BEGIN;",
    )
    .unwrap();
    let before_ignore = Wal::replay(dir.wal()).unwrap().records;
    assert_eq!(
        sql.execute("INSERT INTO t (id, name) VALUES (1, 'ignored') ON CONFLICT DO NOTHING;")
            .unwrap(),
        [SqlResult::Affected(0)]
    );
    assert_eq!(Wal::replay(dir.wal()).unwrap().records, before_ignore);

    let changes = sql
        .execute(
            "INSERT INTO t (id, name) VALUES (1, 'updated')
               ON CONFLICT (id) DO UPDATE SET name = excluded.name, score = excluded.score;
             INSERT INTO t (id, name, score) VALUES (2, 'new', 8)
               ON CONFLICT (id) DO UPDATE SET score = 99;
             INSERT INTO t (id) VALUES (2)
               ON CONFLICT (id) DO UPDATE SET id = 3;",
        )
        .unwrap();
    assert_eq!(changes, vec![SqlResult::Affected(1); 3]);
    sql.execute("SAVEPOINT before_bad;").unwrap();
    let before_error = Wal::replay(dir.wal()).unwrap().records;
    let error = sql
        .execute("INSERT INTO t (id) VALUES (3) ON CONFLICT (id) DO UPDATE SET id = 1;")
        .unwrap_err();
    assert!(
        error.to_string().contains("duplicate primary key"),
        "{error}"
    );
    assert_eq!(Wal::replay(dir.wal()).unwrap().records, before_error);
    assert_requires_rollback(&mut sql, "COMMIT;");
    sql.execute("ROLLBACK TO before_bad; COMMIT;").unwrap();
    drop(sql);

    let mut reopened = SqlEngine::open(dir.wal()).unwrap();
    let results = reopened.execute("SELECT * FROM t ORDER BY id;").unwrap();
    let int = Value::Integer;
    let text = |value: &str| Value::Text(value.into());
    assert_eq!(
        rows(&results[0]).1,
        &[
            vec![int(1), text("updated"), Value::Null, text("preserved")],
            vec![int(3), text("new"), int(8), Value::Null],
        ]
    );
}

#[test]
fn upsert_validates_conflict_bindings_before_insert() {
    let dir = TempDir::new("upsert-binding");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    sql.execute("CREATE TABLE t (id INT PRIMARY KEY, name TEXT);")
        .unwrap();
    for (clause, message) in [
        ("(name) DO NOTHING", "target must be the primary key"),
        ("(missing) DO NOTHING", "unknown column 'MISSING'"),
        ("DO UPDATE SET name = 'x'", "primary-key target"),
        (
            "(id) DO UPDATE SET name = excluded.missing",
            "unknown column 'MISSING'",
        ),
        (
            "(id) DO UPDATE SET name = excluded.id",
            "EXCLUDED column has the wrong type",
        ),
        (
            "(id) DO UPDATE SET name = 'a', name = 'b'",
            "duplicate ON CONFLICT assignment",
        ),
    ] {
        let statement = format!("INSERT INTO t (id) VALUES (1) ON CONFLICT {clause};");
        let error = sql.execute(&statement).unwrap_err();
        assert!(error.to_string().contains(message), "{error}");
    }
    let empty = sql.execute("SELECT * FROM t;").unwrap();
    assert!(rows(&empty[0]).1.is_empty());
}

#[test]
fn returning_projects_inserted_updated_and_deleted_rows() {
    let dir = TempDir::new("returning-rows");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    let results = sql
        .execute(
            "CREATE TABLE t (id INT PRIMARY KEY, value TEXT);
             INSERT INTO t (id, value) VALUES (1, 'a') RETURNING value, id;
             INSERT INTO t (id, value) VALUES (2, 'b') RETURNING *;
             INSERT INTO t (id, value) VALUES (1, 'c')
               ON CONFLICT (id) DO UPDATE SET value = excluded.value RETURNING id, value;
             INSERT INTO t (id, value) VALUES (1, 'ignored')
               ON CONFLICT DO NOTHING RETURNING value;
             UPDATE t SET value = 'new' WHERE id >= 1 RETURNING id, value;
             DELETE FROM t WHERE id = 2 RETURNING *;
             EXPLAIN DELETE FROM t WHERE id = 1 RETURNING id;",
        )
        .unwrap();
    let int = Value::Integer;
    let text = |value: &str| Value::Text(value.into());
    assert_eq!(rows(&results[1]).0, &["VALUE", "ID"]);
    assert_eq!(rows(&results[1]).1, &[vec![text("a"), int(1)]]);
    assert_eq!(rows(&results[2]).0, &["ID", "VALUE"]);
    assert_eq!(rows(&results[2]).1, &[vec![int(2), text("b")]]);
    assert_eq!(rows(&results[3]).1, &[vec![int(1), text("c")]]);
    assert_eq!(rows(&results[4]).0, &["VALUE"]);
    assert!(rows(&results[4]).1.is_empty());
    assert_eq!(
        rows(&results[5]).1,
        &[vec![int(1), text("new")], vec![int(2), text("new")]]
    );
    assert_eq!(rows(&results[6]).1, &[vec![int(2), text("new")]]);
    assert_eq!(
        results[7],
        SqlResult::Explain(
            "IndexLookup(table=T, primary_key=1) -> Filter -> Delete -> Returning".into()
        )
    );
    drop(sql);
    let mut reopened = SqlEngine::open(dir.wal()).unwrap();
    let result = reopened.execute("SELECT * FROM t;").unwrap();
    assert_eq!(rows(&result[0]).1, &[vec![int(1), text("new")]]);
}

#[test]
fn returning_validates_columns_before_appending_and_keeps_savepoint_recovery() {
    let dir = TempDir::new("returning-validation");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    sql.execute(
        "CREATE TABLE t (id INT PRIMARY KEY, value TEXT);
         BEGIN; INSERT INTO t (id, value) VALUES (1, 'old'); SAVEPOINT retry;",
    )
    .unwrap();
    let before = Wal::replay(dir.wal()).unwrap().records;
    for statement in [
        "INSERT INTO t (id) VALUES (2) RETURNING missing;",
        "UPDATE t SET value = 'new' RETURNING missing;",
        "DELETE FROM t WHERE id = 99 RETURNING missing;",
        "EXPLAIN UPDATE t SET value = 'new' RETURNING missing;",
    ] {
        let error = sql.execute(statement).unwrap_err();
        assert!(
            error.to_string().contains("unknown column 'MISSING'"),
            "{error}"
        );
        assert_eq!(Wal::replay(dir.wal()).unwrap().records, before);
        assert_requires_rollback(&mut sql, "COMMIT;");
        sql.execute("ROLLBACK TO retry;").unwrap();
    }
    let output = sql
        .execute("UPDATE t SET value = 'provisional' RETURNING value; ROLLBACK TO retry; COMMIT;")
        .unwrap();
    assert_eq!(
        rows(&output[0]).1,
        &[vec![Value::Text("provisional".into())]]
    );
    drop(sql);
    let mut reopened = SqlEngine::open(dir.wal()).unwrap();
    let result = reopened.execute("SELECT value FROM t;").unwrap();
    assert_eq!(rows(&result[0]).1, &[vec![Value::Text("old".into())]]);
}

#[test]
fn null_predicates_and_not_compose_with_filters_and_left_joins() {
    let dir = TempDir::new("null-filter");
    let mut engine = SqlEngine::open(dir.wal()).unwrap();
    let result = engine
        .execute(
            "CREATE TABLE a (id INT PRIMARY KEY, flag BOOL, score INT, not BOOL);
         CREATE TABLE b (id INT PRIMARY KEY, owner INT);
         INSERT INTO a (id, flag, score, not) VALUES (1, TRUE, 1, TRUE);
         INSERT INTO a (id, flag, score, not) VALUES (2, FALSE, 2, FALSE);
         INSERT INTO a (id, flag, score, not) VALUES (3, NULL, NULL, NULL);
         INSERT INTO b (id, owner) VALUES (1, 1);
         INSERT INTO b (id, owner) VALUES (2, 2);
         SELECT id FROM a WHERE NOT flag;
         SELECT id FROM a WHERE NOT score = 1 AND flag IS NOT NULL;
         SELECT id FROM a WHERE score = 1 IS NULL;
         SELECT id FROM a WHERE not IS NULL;
         SELECT a.id FROM a LEFT JOIN b ON a.id = b.owner WHERE b.id IS NULL;
         SELECT id FROM a WHERE NOT flag OR score IS NULL ORDER BY id;
         UPDATE a SET score = 8 WHERE score IS NULL;
         DELETE FROM a WHERE NOT flag;
         SELECT id, score FROM a ORDER BY id;",
        )
        .unwrap();
    let id = Value::Integer;
    assert_eq!(rows(&result[7]).1, &[vec![id(2)]]);
    assert_eq!(rows(&result[8]).1, &[vec![id(2)]]);
    assert_eq!(rows(&result[9]).1, &[vec![id(3)]]);
    assert_eq!(rows(&result[10]).1, &[vec![id(3)]]);
    assert_eq!(rows(&result[11]).1, &[vec![id(3)]]);
    assert_eq!(rows(&result[12]).1, &[vec![id(2)], vec![id(3)]]);
    assert_eq!(
        rows(&result[15]).1,
        &[vec![id(1), id(1)], vec![id(3), id(8)]]
    );
    assert!(engine
        .execute("SELECT id FROM a WHERE NOT 99;")
        .unwrap_err()
        .to_string()
        .contains("NOT expects a boolean"));
}

#[test]
fn sql_repl_can_recover_a_savepoint_and_close_without_committing_pending_work() {
    let dir = TempDir::new("sql-repl-recovery");
    let mut child = Command::new(env!("CARGO_BIN_EXE_nutdb"))
        .args(["sql", "--repl"])
        .current_dir(&dir.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            b"
CREATE TABLE t (id INT PRIMARY KEY, score INT);
INSERT INTO t (id, score) VALUES (1, 1);
INSERT INTO t (id, score) VALUES (2, NULL);
BEGIN;
SAVEPOINT retry;
UPDATE t SET id = 9;
SELECT id FROM t;
ROLLBACK TO retry;
UPDATE t SET score = 8 WHERE score IS NULL;
COMMIT;
SELECT id, score FROM t ORDER BY id;
BEGIN;
DELETE FROM t WHERE id = 1;
",
        )
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stdout.contains("ROLLBACK TO RETRY"));
    let lines = stdout.lines().collect::<Vec<_>>();
    assert!(lines
        .windows(3)
        .any(|window| window == ["ID | SCORE", "1 | 1", "2 | 8"]));
    assert!(!stdout.contains("nutdb>"));
    assert!(stderr.contains("duplicate primary key"));
    assert!(stderr.contains("transaction is aborted"));
    let mut reopened = SqlEngine::open(dir.0.join("data/nutdb.sql.wal")).unwrap();
    let results = reopened.execute("SELECT COUNT(*) FROM t;").unwrap();
    assert_eq!(rows(&results[0]).1, &[vec![Value::Integer(2)]]);
}

#[test]
fn rollback_to_savepoint_recovers_failed_statement_and_discards_partial_ddl_and_writes() {
    let dir = TempDir::new("sql-savepoint");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    sql.execute(
        "CREATE TABLE t (id INT PRIMARY KEY, score INT);
         INSERT INTO t (id, score) VALUES (1, 1);
         INSERT INTO t (id, score) VALUES (2, 2);
         BEGIN; UPDATE t SET score = 11 WHERE id = 1; SAVEPOINT retry;
         CREATE TABLE scratch (id INT PRIMARY KEY);",
    )
    .unwrap();
    assert!(sql
        .execute("UPDATE t SET id = 9;")
        .unwrap_err()
        .to_string()
        .contains("duplicate primary key"));
    assert!(sql
        .execute("COMMIT;")
        .unwrap_err()
        .to_string()
        .contains("aborted"));
    assert!(sql
        .execute("RELEASE SAVEPOINT retry;")
        .unwrap_err()
        .to_string()
        .contains("aborted"));
    let restored = sql
        .execute(
            "ROLLBACK TO SAVEPOINT retry; SELECT * FROM t ORDER BY id;
         DELETE FROM t WHERE id = 2; ROLLBACK TO retry;
         RELEASE SAVEPOINT retry; COMMIT;",
        )
        .unwrap();
    assert_eq!(restored[0], SqlResult::RolledBackTo("RETRY".to_owned()));
    let value = Value::Integer;
    let expected = [vec![value(1), value(11)], vec![value(2), value(2)]];
    assert_eq!(rows(&restored[1]).1, &expected);
    drop(sql);
    let mut reopened = SqlEngine::open(dir.wal()).unwrap();
    let queried = reopened.execute("SELECT * FROM t ORDER BY id;").unwrap();
    assert_eq!(rows(&queried[0]).1, &expected);
    assert!(reopened
        .execute("SELECT * FROM scratch;")
        .unwrap_err()
        .to_string()
        .contains("unknown table"));
}

#[test]
fn hash_joins_keep_duplicate_matches_and_null_extend_unmatched_rows() {
    let dir = TempDir::new("hash-join");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    sql.execute(
        "CREATE TABLE owners (id INT PRIMARY KEY, name TEXT, region TEXT);
         CREATE TABLE orders (id INT PRIMARY KEY, owner INT, amount INT);
         INSERT INTO owners (id, name, region) VALUES (1, 'ada', 'east');
         INSERT INTO owners (id, name, region) VALUES (2, 'alan', 'west');
         INSERT INTO owners (id, name, region) VALUES (3, 'grace', NULL);
         INSERT INTO orders (id, owner, amount) VALUES (1, 1, 10);
         INSERT INTO orders (id, owner, amount) VALUES (2, 1, 20);
         INSERT INTO orders (id, owner, amount) VALUES (3, NULL, 99);
         INSERT INTO orders (id, owner, amount) VALUES (4, 2, NULL);",
    )
    .unwrap();
    let out = sql
        .execute(
            "SELECT owners.name, orders.amount FROM owners
          INNER JOIN orders ON orders.owner = owners.id WHERE amount > 0 ORDER BY amount DESC;
         SELECT name, orders.id FROM owners LEFT OUTER JOIN orders ON owners.id = orders.owner;
         EXPLAIN SELECT name, amount FROM owners LEFT JOIN orders ON owners.id = orders.owner
          ORDER BY amount DESC LIMIT 1;
         SELECT name, amount FROM owners LEFT JOIN orders ON owners.id = orders.owner
          ORDER BY amount DESC LIMIT 1;
         SELECT name, COUNT(orders.id) AS purchases, SUM(orders.amount) AS total
          FROM owners LEFT JOIN orders ON owners.id = orders.owner GROUP BY owners.name
          ORDER BY purchases DESC;",
        )
        .unwrap();
    let text = |name: &str| Value::Text(name.to_owned());
    let int = Value::Integer;
    assert_eq!(
        rows(&out[0]).1,
        &[vec![text("ada"), int(20)], vec![text("ada"), int(10)]]
    );
    assert_eq!(
        rows(&out[1]).1,
        &[
            vec![text("ada"), int(1)],
            vec![text("ada"), int(2)],
            vec![text("alan"), int(4)],
            vec![text("grace"), Value::Null]
        ]
    );
    assert_eq!(out[2], SqlResult::Explain(
        "HashJoin(kind=LEFT, left=OWNERS, right=ORDERS, on=OWNERS.ID=ORDERS.OWNER) -> TopN(ORDERS.AMOUNT DESC, limit=1) -> Project".to_owned()
    ));
    assert_eq!(rows(&out[3]).1, &[vec![text("ada"), int(20)]]);
    assert_eq!(
        rows(&out[4]).1,
        &[
            vec![text("ada"), int(2), int(30)],
            vec![text("alan"), int(1), Value::Null],
            vec![text("grace"), int(0), Value::Null]
        ]
    );
}

#[test]
fn self_join_aliases_resolve_on_one_snapshot_and_observe_pending_rows() {
    let dir = TempDir::new("self-join-snapshot");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    sql.execute(
        "CREATE TABLE people (id INT PRIMARY KEY, name TEXT, manager INT);
         INSERT INTO people (id, name, manager) VALUES (1, 'root', NULL);
         INSERT INTO people (id, name, manager) VALUES (2, 'child', 1);
         BEGIN;
         UPDATE people SET name = 'changed' WHERE id = 1;
         INSERT INTO people (id, name, manager) VALUES (3, 'leaf', 2);",
    )
    .unwrap();
    let query = "SELECT emp.name, boss.name FROM people AS emp
        LEFT JOIN people AS boss ON emp.manager = boss.id ORDER BY emp.id;";
    let result = sql.execute(query).unwrap();
    let (columns, visible) = rows(&result[0]);
    let text = |name: &str| Value::Text(name.to_owned());
    assert_eq!(columns, &["EMP.NAME", "BOSS.NAME"]);
    assert_eq!(
        visible,
        &[
            vec![text("changed"), Value::Null],
            vec![text("child"), text("changed")],
            vec![text("leaf"), text("child")]
        ]
    );
    sql.execute("ROLLBACK;").unwrap();
    drop(sql);
    let result = SqlEngine::open(dir.wal()).unwrap().execute(query).unwrap();
    assert_eq!(
        rows(&result[0]).1,
        &[
            vec![text("root"), Value::Null],
            vec![text("child"), text("root")]
        ]
    );
}

#[test]
fn indexed_join_resolves_text_keys_against_the_transaction_overlay() {
    let dir = TempDir::new("indexed-join-overlay");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    sql.execute(
        "CREATE TABLE parent (code TEXT PRIMARY KEY, value INT);
         CREATE TABLE child (id INT PRIMARY KEY, parent_code TEXT);
         INSERT INTO parent (code, value) VALUES ('retired', 7);
         INSERT INTO parent (code, value) VALUES ('existing', 9);
         INSERT INTO child (id, parent_code) VALUES (1, 'retired');
         INSERT INTO child (id, parent_code) VALUES (2, 'λ');
         INSERT INTO child (id, parent_code) VALUES (3, NULL);
         INSERT INTO child (id, parent_code) VALUES (4, 'existing');
         INSERT INTO child (id, parent_code) VALUES (5, 'λ');
         BEGIN;
         DELETE FROM parent WHERE code = 'retired';
         UPDATE parent SET value = 10 WHERE code = 'existing';
         INSERT INTO parent (code, value) VALUES ('λ', 20);",
    )
    .unwrap();
    let left = "SELECT child.id, value FROM child LEFT JOIN parent
                ON parent.code = child.parent_code ORDER BY child.id;";
    let explain = sql.execute(&format!("EXPLAIN {left}")).unwrap();
    assert_eq!(explain[0], SqlResult::Explain(
        "IndexJoin(kind=LEFT, left=CHILD, right=PARENT, on=CHILD.PARENT_CODE=PARENT.CODE) -> Project -> Sort(CHILD.ID ASC)".to_owned()
    ));
    let int = Value::Integer;
    let null = Value::Null;
    let visible = sql.execute(left).unwrap();
    assert_eq!(
        rows(&visible[0]).1,
        &[
            vec![int(1), null.clone()],
            vec![int(2), int(20)],
            vec![int(3), null.clone()],
            vec![int(4), int(10)],
            vec![int(5), int(20)],
        ],
    );
    let inner = sql
        .execute(
            "SELECT child.id FROM child JOIN parent ON child.parent_code = parent.code
         WHERE value > 10 ORDER BY child.id DESC LIMIT 1;",
        )
        .unwrap();
    assert_eq!(rows(&inner[0]).1, &[vec![int(5)]]);

    sql.execute("ROLLBACK;").unwrap();
    drop(sql);
    let original = SqlEngine::open(dir.wal()).unwrap().execute(left).unwrap();
    assert_eq!(
        rows(&original[0]).1,
        &[
            vec![int(1), int(7)],
            vec![int(2), null.clone()],
            vec![int(3), null.clone()],
            vec![int(4), int(9)],
            vec![int(5), null],
        ],
    );
}

#[test]
fn joins_validate_bindings_even_for_empty_inputs() {
    let dir = TempDir::new("hash-join-rejections");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    sql.execute(
        "CREATE TABLE a (id INT PRIMARY KEY, note TEXT);
        CREATE TABLE b (id INT PRIMARY KEY, a_id INT, flag BOOL);",
    )
    .unwrap();
    for (query, expected) in [
        (
            "SELECT id FROM a JOIN b ON a.id = b.a_id;",
            "ambiguous JOIN column",
        ),
        (
            "EXPLAIN SELECT a.id FROM a JOIN b ON a.id = b.flag;",
            "different types",
        ),
        (
            "SELECT a.id FROM a JOIN b ON a.note = a.id;",
            "one column from each",
        ),
        (
            "SELECT a.missing FROM a JOIN b ON a.id = b.a_id;",
            "unknown JOIN column",
        ),
        (
            "SELECT a.id FROM a JOIN a ON a.id = a.id;",
            "distinct names",
        ),
        (
            "SELECT a.id FROM a JOIN b ON a.id > b.a_id;",
            "'=' in JOIN condition",
        ),
    ] {
        assert!(
            sql.execute(query)
                .unwrap_err()
                .to_string()
                .contains(expected),
            "{query}"
        );
    }
    let empty = sql
        .execute("SELECT * FROM a LEFT JOIN b ON a.id = b.a_id;")
        .unwrap();
    assert!(rows(&empty[0]).1.is_empty());
}

#[test]
fn grouped_aggregates_use_the_transaction_view_and_sort_by_alias() {
    let dir = TempDir::new("grouped-aggregates");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    sql.execute(
        "CREATE TABLE orders (id INT PRIMARY KEY, region TEXT, amount INT);
         INSERT INTO orders (id, region, amount) VALUES (1, 'east', 7);
         INSERT INTO orders (id, region, amount) VALUES (2, 'east', NULL);
         INSERT INTO orders (id, region, amount) VALUES (3, 'west', 9);
         BEGIN;
         UPDATE orders SET amount = 12 WHERE id = 1;
         DELETE FROM orders WHERE id = 3;
         INSERT INTO orders (id, region, amount) VALUES (4, NULL, 17);
         INSERT INTO orders (id, region, amount) VALUES (5, NULL, -3);",
    )
    .unwrap();
    let query = "SELECT region, COUNT(*), COUNT(amount), SUM(amount) AS total,
                 MIN(amount), MAX(amount) FROM orders WHERE id > 0
                 GROUP BY region ORDER BY total DESC LIMIT 2;";
    let result = sql.execute(query).unwrap();
    assert_eq!(
        rows(&result[0]),
        (
            &[
                "REGION",
                "COUNT(*)",
                "COUNT(AMOUNT)",
                "TOTAL",
                "MIN(AMOUNT)",
                "MAX(AMOUNT)"
            ]
            .map(str::to_owned)[..],
            &[
                vec![
                    Value::Null,
                    Value::Integer(2),
                    Value::Integer(2),
                    Value::Integer(14),
                    Value::Integer(-3),
                    Value::Integer(17)
                ],
                vec![
                    Value::Text("east".to_owned()),
                    Value::Integer(2),
                    Value::Integer(1),
                    Value::Integer(12),
                    Value::Integer(12),
                    Value::Integer(12)
                ],
            ][..]
        )
    );
    let plan = sql.execute(&format!("EXPLAIN {query}")).unwrap();
    assert_eq!(plan[0], SqlResult::Explain(
        "Scan(table=ORDERS) -> Filter -> Aggregate(group_by=REGION) -> Project -> Sort(TOTAL DESC) -> Limit(2)".to_owned()
    ));
    sql.execute("ROLLBACK;").unwrap();
    drop(sql);
    let mut reopened = SqlEngine::open(dir.wal()).unwrap();
    let base = reopened.execute(query).unwrap();
    assert_eq!(rows(&base[0]).1[0][0], Value::Text("west".to_owned()));
    assert_eq!(rows(&base[0]).1[1][3], Value::Integer(7));
}

#[test]
fn aggregate_empty_inputs_and_primary_key_lookups() {
    let dir = TempDir::new("aggregate-empty");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    let out = sql
        .execute(
            "CREATE TABLE t (id INT PRIMARY KEY, note TEXT, score INT);
         SELECT COUNT(*), COUNT(score), SUM(score), MIN(note), MAX(score) FROM t;
         SELECT note, COUNT(*) FROM t GROUP BY note;
         INSERT INTO t (id, note) VALUES (1, 'one');
         SELECT COUNT(*), COUNT(score), SUM(score), MIN(note), MAX(score) FROM t WHERE id = 1;
         EXPLAIN SELECT COUNT(*) FROM t WHERE id = 2;
         SELECT COUNT(*) FROM t WHERE id = 2;",
        )
        .unwrap();
    assert_eq!(
        rows(&out[1]).1,
        &[vec![
            Value::Integer(0),
            Value::Integer(0),
            Value::Null,
            Value::Null,
            Value::Null
        ]]
    );
    assert!(rows(&out[2]).1.is_empty());
    assert_eq!(
        rows(&out[4]).1,
        &[vec![
            Value::Integer(1),
            Value::Integer(0),
            Value::Null,
            Value::Text("one".to_owned()),
            Value::Null
        ]]
    );
    assert_eq!(
        out[5],
        SqlResult::Explain(
            "IndexLookup(table=T, primary_key=2) -> Filter -> Aggregate(group_by=) -> Project"
                .to_owned()
        )
    );
    assert_eq!(rows(&out[6]).1, &[vec![Value::Integer(0)]]);
}

#[test]
fn aggregate_binding_errors_and_checked_sum() {
    let dir = TempDir::new("aggregate-boundary");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    sql.execute(
        "CREATE TABLE t (id INT PRIMARY KEY, label TEXT, score INT);
         INSERT INTO t (id, label, score) VALUES (1, 'a', 9223372036854775807);
         INSERT INTO t (id, label, score) VALUES (2, 'b', 1);",
    )
    .unwrap();
    for (query, expected) in [
        ("SELECT SUM(score) FROM t;", "SUM exceeds"),
        ("SELECT id, COUNT(*) FROM t;", "must appear in GROUP BY"),
        (
            "EXPLAIN SELECT SUM(label) FROM t;",
            "SUM requires an integer",
        ),
        ("SELECT COUNT(*) FROM t GROUP BY missing;", "unknown column"),
        (
            "SELECT COUNT(*) FROM t ORDER BY missing;",
            "unknown aggregate output",
        ),
    ] {
        assert!(sql
            .execute(query)
            .unwrap_err()
            .to_string()
            .contains(expected));
    }
    let out = sql
        .execute(
            "INSERT INTO t (id, label, score) VALUES (3, 'c', -1);
         SELECT SUM(score) FROM t;",
        )
        .unwrap();
    assert_eq!(rows(&out[1]).1, &[vec![Value::Integer(i64::MAX)]]);
}

#[test]
fn top_n_matches_a_stable_full_sort_with_private_writes_and_nulls() {
    let dir = TempDir::new("top-n");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    sql.execute(
        "CREATE TABLE scores (id INT PRIMARY KEY, score INT);
         INSERT INTO scores (id, score) VALUES (1, 9);
         INSERT INTO scores (id, score) VALUES (2, 9);
         INSERT INTO scores (id, score) VALUES (3, NULL);
         INSERT INTO scores (id, score) VALUES (4, 7);
         BEGIN;
         DELETE FROM scores WHERE id = 1;
         UPDATE scores SET score = 9 WHERE id = 4;
         INSERT INTO scores (id, score) VALUES (0, 9);
         INSERT INTO scores (id, score) VALUES (5, -1);",
    )
    .unwrap();

    for direction in ["ASC", "DESC"] {
        let query = format!("SELECT id FROM scores WHERE id >= 0 ORDER BY score {direction}");
        let full = sql.execute(&format!("{query};")).unwrap();
        let expected = if direction == "ASC" {
            vec![3, 5, 0, 2, 4]
        } else {
            vec![0, 2, 4, 5, 3]
        };
        let expected: Vec<_> = expected
            .into_iter()
            .map(|id| vec![Value::Integer(id)])
            .collect();
        assert_eq!(rows(&full[0]).1, expected);
        for limit in [0, 1, 2, 4, 10] {
            let limited = sql.execute(&format!("{query} LIMIT {limit};")).unwrap();
            assert_eq!(rows(&limited[0]).1, &expected[..limit.min(expected.len())]);
        }
    }
    let result = sql
        .execute(
            "EXPLAIN SELECT id FROM scores WHERE id = 4 ORDER BY score DESC LIMIT 1;
             SELECT id FROM scores WHERE id = 4 ORDER BY score DESC LIMIT 1;",
        )
        .unwrap();
    assert_eq!(
        result[0],
        SqlResult::Explain(
            "IndexLookup(table=SCORES, primary_key=4) -> Filter -> TopN(SCORE DESC, limit=1) -> Project"
                .to_owned()
        )
    );
    assert_eq!(rows(&result[1]).1, &[vec![Value::Integer(4)]]);
    sql.execute("ROLLBACK;").unwrap();
}

#[test]
fn create_insert_select_order_limit_update_delete_and_reopen() {
    let dir = TempDir::new("end-to-end");
    let path = dir.wal();
    {
        let mut sql = SqlEngine::open(&path).unwrap();
        sql.execute(
            "CREATE TABLE users (
                id INT PRIMARY KEY,
                name TEXT,
                active BOOLEAN
            );
            INSERT INTO users (id, name, active) VALUES (3, 'Alan', TRUE);
            INSERT INTO users (id, name, active) VALUES (1, 'Ada', TRUE);
            INSERT INTO users (id, name, active) VALUES (2, 'Grace', FALSE);",
        )
        .unwrap();

        let result = sql
            .execute(
                "SELECT id, name FROM users
                 WHERE active = TRUE ORDER BY name DESC LIMIT 2;",
            )
            .unwrap();
        let (columns, rows) = rows(&result[0]);
        assert_eq!(columns, ["ID", "NAME"]);
        assert_eq!(
            rows,
            [
                vec![Value::Integer(3), Value::Text("Alan".into())],
                vec![Value::Integer(1), Value::Text("Ada".into())],
            ]
        );

        assert_eq!(
            sql.execute("UPDATE users SET active = TRUE WHERE id = 2;")
                .unwrap()[0],
            SqlResult::Affected(1)
        );
        assert_eq!(
            sql.execute("DELETE FROM users WHERE id = 3;").unwrap()[0],
            SqlResult::Affected(1)
        );
    }

    let mut reopened = SqlEngine::open(&path).unwrap();
    let result = reopened
        .execute("SELECT id, name FROM users ORDER BY id;")
        .unwrap();
    let (_, rows) = rows(&result[0]);
    assert_eq!(
        rows,
        [
            vec![Value::Integer(1), Value::Text("Ada".into())],
            vec![Value::Integer(2), Value::Text("Grace".into())],
        ]
    );
}

#[test]
fn begin_commit_and_rollback_control_visibility() {
    let dir = TempDir::new("transactions");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    sql.execute("CREATE TABLE t (id INT PRIMARY KEY, value TEXT);")
        .unwrap();

    let results = sql
        .execute(
            "BEGIN;
             INSERT INTO t (id, value) VALUES (1, 'rolled back');
             ROLLBACK;",
        )
        .unwrap();
    assert_eq!(results[0], SqlResult::Begun);
    assert_eq!(results[2], SqlResult::RolledBack);
    assert!(rows(&sql.execute("SELECT * FROM t;").unwrap()[0])
        .1
        .is_empty());

    let results = sql
        .execute(
            "BEGIN;
             INSERT INTO t (id, value) VALUES (2, 'committed');
             COMMIT;",
        )
        .unwrap();
    assert_eq!(results[2], SqlResult::Committed);
    assert_eq!(
        rows(&sql.execute("SELECT * FROM t;").unwrap()[0]).1.len(),
        1
    );
}

#[test]
fn null_uses_three_valued_logic() {
    let dir = TempDir::new("null");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    sql.execute(
        "CREATE TABLE notes (id INT PRIMARY KEY, note TEXT, enabled BOOLEAN);
         INSERT INTO notes (id, note, enabled) VALUES (1, NULL, TRUE);
         INSERT INTO notes (id, note, enabled) VALUES (2, 'text', FALSE);",
    )
    .unwrap();

    for query in [
        "SELECT * FROM notes WHERE note = NULL;",
        "SELECT * FROM notes WHERE note != 'text';",
        "SELECT * FROM notes WHERE enabled = FALSE AND note = NULL;",
    ] {
        assert!(rows(&sql.execute(query).unwrap()[0]).1.is_empty());
    }
    let result = sql
        .execute("SELECT id FROM notes WHERE note = NULL OR id = 2;")
        .unwrap();
    assert_eq!(rows(&result[0]).1, [vec![Value::Integer(2)]]);
}

#[test]
fn explain_uses_primary_key_index_and_reports_full_scan() {
    let dir = TempDir::new("explain");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    sql.execute("CREATE TABLE items (id INT PRIMARY KEY, name TEXT);")
        .unwrap();
    let indexed = sql
        .execute("EXPLAIN SELECT * FROM items WHERE id = 42;")
        .unwrap();
    let scanned = sql
        .execute("EXPLAIN SELECT * FROM items WHERE name = 'x';")
        .unwrap();
    assert!(matches!(&indexed[0], SqlResult::Explain(plan) if plan.contains("IndexLookup")));
    assert!(matches!(&scanned[0], SqlResult::Explain(plan) if plan.contains("Scan")));
}

#[test]
fn syntax_errors_include_the_source_position() {
    let dir = TempDir::new("errors");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    let error = sql.execute("SELECT * FORM missing;").unwrap_err();
    let message = error.to_string();
    assert!(message.contains("byte 9"), "{message}");
    assert!(message.contains("expected"), "{message}");
}

#[test]
fn duplicate_primary_keys_and_wrong_types_are_rejected() {
    let dir = TempDir::new("validation");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    sql.execute("CREATE TABLE t (id INT PRIMARY KEY, name TEXT);")
        .unwrap();
    sql.execute("INSERT INTO t (id, name) VALUES (1, 'ok');")
        .unwrap();
    assert!(sql
        .execute("INSERT INTO t (id, name) VALUES (1, 'duplicate');")
        .is_err());
    assert!(sql
        .execute("INSERT INTO t (id, name) VALUES ('wrong', 'type');")
        .is_err());
}

fn create_transaction_test_table(sql: &mut SqlEngine) {
    sql.execute(
        "CREATE TABLE t (id INT PRIMARY KEY, value TEXT);
         INSERT INTO t (id, value) VALUES (1, NULL);
         INSERT INTO t (id, value) VALUES (2, 'two');",
    )
    .unwrap();
}

fn assert_original_rows(sql: &mut SqlEngine) {
    let result = sql.execute("SELECT * FROM t ORDER BY id;").unwrap();
    assert_eq!(
        rows(&result[0]).1,
        [
            vec![Value::Integer(1), Value::Null],
            vec![Value::Integer(2), Value::Text("two".into())],
        ]
    );
}

fn assert_requires_rollback(sql: &mut SqlEngine, statement: &str) {
    let error = sql.execute(statement).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert!(
        error.to_string().contains("transaction is aborted"),
        "{error}"
    );
    assert!(error.to_string().contains("ROLLBACK"), "{error}");
}

#[test]
fn failed_multi_row_statements_abort_the_whole_explicit_transaction() {
    for (name, statement, expected_error) in [
        (
            "update-duplicate",
            "UPDATE t SET id = 9;",
            "duplicate primary key",
        ),
        (
            "update-filter",
            "UPDATE t SET value = 'changed' WHERE id = 1 OR value = 1;",
            "cannot compare different types",
        ),
        (
            "delete-filter",
            "DELETE FROM t WHERE id = 1 OR value = 1;",
            "cannot compare different types",
        ),
    ] {
        let dir = TempDir::new(name);
        {
            let mut sql = SqlEngine::open(dir.wal()).unwrap();
            create_transaction_test_table(&mut sql);
            sql.execute(
                "BEGIN;
                 INSERT INTO t (id, value) VALUES (3, 'earlier write');
                 CREATE TABLE pending (id INT PRIMARY KEY);",
            )
            .unwrap();

            // The first row is changed before the second row triggers the error.
            let error = sql.execute(statement).unwrap_err();
            assert!(error.to_string().contains(expected_error), "{error}");
            for blocked in [
                "COMMIT;",
                "COMMIT;",
                "BEGIN;",
                "SELECT * FROM t;",
                "EXPLAIN SELECT * FROM t;",
                "INSERT INTO t (id, value) VALUES (4, 'blocked');",
                "UPDATE t SET value = 'blocked';",
                "DELETE FROM t;",
                "CREATE TABLE blocked (id INT PRIMARY KEY);",
            ] {
                assert_requires_rollback(&mut sql, blocked);
            }

            assert_eq!(sql.execute("ROLLBACK;").unwrap(), [SqlResult::RolledBack]);
            assert_original_rows(&mut sql);
            assert!(sql.execute("SELECT * FROM pending;").is_err());
            assert!(sql.execute("SELECT * FROM blocked;").is_err());
        }
        let mut reopened = SqlEngine::open(dir.wal()).unwrap();
        assert_original_rows(&mut reopened);
        assert!(reopened.execute("SELECT * FROM pending;").is_err());
        assert!(reopened.execute("SELECT * FROM blocked;").is_err());
        assert_eq!(
            reopened
                .execute("BEGIN; UPDATE t SET value = 'recovered' WHERE id = 1; COMMIT;")
                .unwrap(),
            [
                SqlResult::Begun,
                SqlResult::Affected(1),
                SqlResult::Committed
            ]
        );
        drop(reopened);
        let mut reopened = SqlEngine::open(dir.wal()).unwrap();
        let result = reopened
            .execute("SELECT value FROM t WHERE id = 1;")
            .unwrap();
        assert_eq!(rows(&result[0]).1, [vec![Value::Text("recovered".into())]]);
    }
}

#[test]
fn dropping_a_failed_transaction_never_replays_partial_writes() {
    let dir = TempDir::new("failed-drop");
    {
        let mut sql = SqlEngine::open(dir.wal()).unwrap();
        create_transaction_test_table(&mut sql);
        sql.execute("BEGIN; INSERT INTO t (id, value) VALUES (3, 'uncommitted');")
            .unwrap();
        assert!(sql.execute("UPDATE t SET id = 9;").is_err());
        assert_requires_rollback(&mut sql, "COMMIT;");
        // Deliberately omit ROLLBACK so recovery must discard uncommitted WAL writes.
    }
    let mut reopened = SqlEngine::open(dir.wal()).unwrap();
    assert_original_rows(&mut reopened);
}

#[test]
fn frontend_and_read_errors_also_abort_active_transactions() {
    for (name, statement, expected_error) in [
        ("parse", "SELECT * FORM t;", "byte 9"),
        (
            "lex",
            "SELECT * FROM t WHERE value = 'oops;",
            "unterminated",
        ),
        ("read", "SELECT missing FROM t;", "unknown column"),
        ("explain", "EXPLAIN SELECT * FROM missing;", "unknown table"),
        (
            "ddl",
            "CREATE TABLE t (id INT PRIMARY KEY);",
            "already exists",
        ),
        (
            "insert",
            "INSERT INTO t (id) VALUES (1);",
            "duplicate primary key",
        ),
        (
            "type",
            "INSERT INTO t (id, value) VALUES (4, TRUE);",
            "wrong column type",
        ),
        ("nested-begin", "BEGIN;", "already active"),
    ] {
        let dir = TempDir::new(&format!("abort-{name}"));
        {
            let mut sql = SqlEngine::open(dir.wal()).unwrap();
            create_transaction_test_table(&mut sql);
            sql.execute("BEGIN; DELETE FROM t;").unwrap();
            // Keep a duplicate key available for the INSERT case.
            sql.execute("INSERT INTO t (id, value) VALUES (1, 'uncommitted');")
                .unwrap();
            let error = sql.execute(statement).unwrap_err();
            assert!(error.to_string().contains(expected_error), "{error}");
            assert_requires_rollback(&mut sql, "COMMIT;");
            sql.execute("ROLLBACK;").unwrap();
            assert_original_rows(&mut sql);
        }
        let mut reopened = SqlEngine::open(dir.wal()).unwrap();
        assert_original_rows(&mut reopened);
    }
}

#[test]
fn a_batch_stops_at_the_error_even_when_rollback_follows() {
    let dir = TempDir::new("batch-abort");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    create_transaction_test_table(&mut sql);
    let error = sql
        .execute(
            "BEGIN;
             INSERT INTO t (id, value) VALUES (3, 'earlier write');
             UPDATE t SET id = 9;
             ROLLBACK;
             INSERT INTO t (id, value) VALUES (4, 'not reached');",
        )
        .unwrap_err();
    assert!(error.to_string().contains("duplicate primary key"));
    assert_requires_rollback(&mut sql, "COMMIT; ROLLBACK;");
    assert_requires_rollback(&mut sql, "SELECT * FROM t;");
    let result = sql
        .execute("ROLLBACK; BEGIN; SELECT * FROM t; COMMIT;")
        .unwrap();
    assert_eq!(result[0], SqlResult::RolledBack);
    assert_eq!(result[1], SqlResult::Begun);
    assert_eq!(result[3], SqlResult::Committed);
    assert_original_rows(&mut sql);
    drop(sql);
    assert_original_rows(&mut SqlEngine::open(dir.wal()).unwrap());
}

#[test]
fn a_batch_is_fully_parsed_before_transaction_control_runs() {
    let dir = TempDir::new("batch-parse");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    create_transaction_test_table(&mut sql);
    assert!(sql
        .execute("BEGIN; DELETE FROM t; SELECT * FORM t;")
        .is_err());
    // The malformed batch did not execute BEGIN or DELETE.
    assert!(sql
        .execute("COMMIT;")
        .unwrap_err()
        .to_string()
        .contains("no active"));
    assert_original_rows(&mut sql);

    sql.execute("BEGIN; DELETE FROM t;").unwrap();
    assert!(sql.execute("COMMIT; SELECT * FORM t;").is_err());
    assert_requires_rollback(&mut sql, "COMMIT;");
    // A malformed statement after ROLLBACK prevents that ROLLBACK, too.
    assert!(sql.execute("ROLLBACK; SELECT * FORM t;").is_err());
    assert_requires_rollback(&mut sql, "SELECT * FROM t;");
    sql.execute("ROLLBACK;").unwrap();
    assert_original_rows(&mut sql);
    drop(sql);
    assert_original_rows(&mut SqlEngine::open(dir.wal()).unwrap());
}

#[test]
fn errors_outside_transactions_do_not_poison_the_next_transaction() {
    let dir = TempDir::new("autocommit-recovery");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    create_transaction_test_table(&mut sql);
    assert!(sql.execute("UPDATE t SET id = 9;").is_err());
    assert_original_rows(&mut sql);
    assert!(sql.execute("SELECT * FORM t;").is_err());
    assert!(sql.execute("COMMIT;").is_err());
    assert!(sql.execute("ROLLBACK;").is_err());
    sql.execute("BEGIN; ROLLBACK;").unwrap();
    assert!(sql.execute("ROLLBACK;").is_err());
    sql.execute("BEGIN; UPDATE t SET value = 'committed' WHERE id = 1; COMMIT;")
        .unwrap();
    drop(sql);
    let mut reopened = SqlEngine::open(dir.wal()).unwrap();
    let result = reopened
        .execute("SELECT value FROM t WHERE id = 1;")
        .unwrap();
    assert_eq!(rows(&result[0]).1, [vec![Value::Text("committed".into())]]);
}

#[test]
fn errors_do_not_undo_earlier_commits_or_execute_later_statements() {
    for (name, begin, commit) in [("autocommit", "", ""), ("explicit", "BEGIN;", "COMMIT;")] {
        let dir = TempDir::new(&format!("batch-commit-{name}"));
        let mut sql = SqlEngine::open(dir.wal()).unwrap();
        create_transaction_test_table(&mut sql);
        assert!(sql
            .execute(&format!(
                "{begin} INSERT INTO t (id, value) VALUES (3, 'committed'); {commit}
                 UPDATE t SET id = 9;
                 INSERT INTO t (id, value) VALUES (4, 'not reached');"
            ))
            .is_err());
        let result = sql.execute("SELECT id FROM t ORDER BY id;").unwrap();
        assert_eq!(
            rows(&result[0]).1,
            [
                vec![Value::Integer(1)],
                vec![Value::Integer(2)],
                vec![Value::Integer(3)]
            ]
        );
        drop(sql);
        let mut reopened = SqlEngine::open(dir.wal()).unwrap();
        assert_eq!(
            reopened.execute("SELECT id FROM t ORDER BY id;").unwrap(),
            result
        );
    }
}

#[test]
fn pages_match_slices_after_filter_sort_join_and_grouping() {
    let dir = TempDir::new("pages");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    sql.execute(
        "CREATE TABLE t (id INT PRIMARY KEY, score INT);
        INSERT INTO t (id, score) VALUES (1, 20);
        INSERT INTO t (id, score) VALUES (2, 10);
        INSERT INTO t (id, score) VALUES (3, 20);",
    )
    .unwrap();
    for query in [
        "SELECT * FROM t",
        "SELECT id FROM t WHERE score = 20",
        "SELECT id FROM t ORDER BY score DESC",
        "SELECT score, COUNT(*) FROM t GROUP BY score ORDER BY score",
        "SELECT a.id FROM t AS a JOIN t AS b ON a.id = b.id ORDER BY a.id",
    ] {
        let all = sql.execute(&format!("{query};")).unwrap();
        let data = rows(&all[0]).1;
        for offset in 0..=data.len() + 1 {
            let start = offset.min(data.len());
            let page = sql
                .execute(&format!("{query} LIMIT 1 OFFSET {offset};"))
                .unwrap();
            assert_eq!(rows(&page[0]).1, &data[start..(start + 1).min(data.len())]);
            let tail = sql.execute(&format!("{query} OFFSET {offset};")).unwrap();
            assert_eq!(rows(&tail[0]).1, &data[start..]);
        }
    }
    assert!(sql.execute("SELECT * FROM t OFFSET -1;").is_err());
    assert!(sql.execute("SELECT * FROM t OFFSET;").is_err());
}

#[test]
fn plain_pages_count_only_visible_rows_across_private_and_committed_keys() {
    let dir = TempDir::new("visible-pages");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    sql.execute(
        "CREATE TABLE items (id TEXT PRIMARY KEY, name TEXT);
         INSERT INTO items (id, name) VALUES ('b', 'old');
         INSERT INTO items (id, name) VALUES ('c', 'deleted');
         INSERT INTO items (id, name) VALUES ('e', 'original');
         BEGIN;
         INSERT INTO items (id, name) VALUES ('a', 'first');
         UPDATE items SET name = 'new' WHERE id = 'b';
         DELETE FROM items WHERE id = 'c';
         INSERT INTO items (id, name) VALUES ('d', 'middle');
         INSERT INTO items (id, name) VALUES ('f', 'tail');",
    )
    .unwrap();
    for projection in ["*", "name, id, name"] {
        let query = format!("SELECT {projection} FROM items");
        let all = sql.execute(&format!("{query};")).unwrap();
        let (names, data) = rows(&all[0]);
        assert_eq!(data.len(), 5);
        for offset in 0..=6 {
            for limit in [0, 1, 2, 6] {
                let page = sql
                    .execute(&format!("{query} LIMIT {limit} OFFSET {offset};"))
                    .unwrap();
                assert_eq!(
                    rows(&page[0]),
                    (names, &data[offset.min(5)..(offset + limit).min(5)])
                );
            }
        }
    }
    let plans = sql
        .execute(
            "EXPLAIN SELECT * FROM items LIMIT 2 OFFSET 3;
        EXPLAIN SELECT id FROM items OFFSET 1;
        EXPLAIN SELECT * FROM items WHERE id != 'b' LIMIT 1;",
        )
        .unwrap();
    assert_eq!(
        plans[0],
        SqlResult::Explain("PageScan(table=ITEMS, offset=3, limit=2) -> Project".into())
    );
    assert_eq!(
        plans[1],
        SqlResult::Explain("PageScan(table=ITEMS, offset=1) -> Project".into())
    );
    assert_eq!(
        plans[2],
        SqlResult::Explain("Scan(table=ITEMS) -> Filter -> Project -> Limit(1)".into())
    );
    let empty = sql
        .execute("SELECT * FROM items LIMIT 2 OFFSET 2147483647;")
        .unwrap();
    assert!(rows(&empty[0]).1.is_empty());
    sql.execute("ROLLBACK;").unwrap();
    assert!(sql.execute("SELECT missing FROM items LIMIT 0;").is_err());
}

#[test]
fn count_scan_matches_filtered_count_through_mutations_and_reopen() {
    let dir = TempDir::new("count-scan");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    let compare = |sql: &mut SqlEngine, expected| {
        let result = sql
            .execute(
                "SELECT COUNT(*) AS n, COUNT(*) AS total FROM items ORDER BY n DESC;
             SELECT COUNT(*) AS n, COUNT(*) AS total FROM items WHERE id IS NOT NULL;",
            )
            .unwrap();
        assert_eq!(result[0], result[1]);
        assert_eq!(rows(&result[0]).1, &[vec![Value::Integer(expected); 2]]);
    };
    sql.execute(
        "CREATE TABLE items (id INT PRIMARY KEY, name TEXT);
         CREATE TABLE items_extra (id INT PRIMARY KEY);
         INSERT INTO items_extra (id) VALUES (1);",
    )
    .unwrap();
    compare(&mut sql, 0);
    sql.execute(
        "INSERT INTO items (id, name) VALUES (1, NULL);
         INSERT INTO items (id, name) VALUES (2, 'old');
         BEGIN;
         UPDATE items SET name = 'new' WHERE id = 2;
         DELETE FROM items WHERE id = 1;
         SAVEPOINT one;
         INSERT INTO items (id) VALUES (3);
         INSERT INTO items (id) VALUES (4);",
    )
    .unwrap();
    compare(&mut sql, 3);
    sql.execute("ROLLBACK TO one;").unwrap();
    compare(&mut sql, 1);
    sql.execute("ROLLBACK;").unwrap();
    compare(&mut sql, 2);
    sql.execute("DELETE FROM items WHERE id = 2;").unwrap();
    drop(sql);
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    compare(&mut sql, 1);
    let result = sql
        .execute(
            "SELECT COUNT(name) FROM items;
         SELECT COUNT(*) FROM items LIMIT 0;
         SELECT COUNT(*) FROM items LIMIT 1 OFFSET 1;",
        )
        .unwrap();
    assert_eq!(rows(&result[0]).1, &[vec![Value::Integer(0)]]);
    assert!(rows(&result[1]).1.is_empty() && rows(&result[2]).1.is_empty());
}

#[test]
fn count_scan_keeps_binding_errors_and_only_counts_unfiltered_rows() {
    let dir = TempDir::new("count-plan");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    sql.execute("CREATE TABLE items (id INT PRIMARY KEY, name TEXT);")
        .unwrap();
    let plan = sql
        .execute("EXPLAIN SELECT COUNT(*) FROM items LIMIT 1 OFFSET 1;")
        .unwrap();
    assert_eq!(
        plan[0],
        SqlResult::Explain("CountScan(table=ITEMS) -> Offset(1) -> Limit(1)".into())
    );
    for query in [
        "SELECT COUNT(*) FROM items WHERE id = 2",
        "SELECT COUNT(name) FROM items",
        "SELECT COUNT(*), SUM(id) FROM items",
        "SELECT COUNT(*) FROM items GROUP BY name",
    ] {
        let plan = sql.execute(&format!("EXPLAIN {query};")).unwrap();
        assert!(matches!(&plan[0], SqlResult::Explain(text) if !text.contains("CountScan")));
    }
    for query in [
        "SELECT COUNT(*) AS n FROM items ORDER BY missing LIMIT 0;",
        "SELECT COUNT(*) AS n, COUNT(*) AS n FROM items ORDER BY n;",
    ] {
        assert!(sql.execute(query).is_err());
        assert!(sql.execute(&format!("EXPLAIN {query}")).is_err());
    }
}

#[test]
fn ranked_pages_match_stable_sort_with_overlay_and_reopen() {
    let dir = TempDir::new("ranked-pages");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    sql.execute(
        "CREATE TABLE page (name TEXT, id INT PRIMARY KEY, enabled BOOL, score INT);
         INSERT INTO page (id, name, enabled, score) VALUES (257, 'café', TRUE, -3);
         INSERT INTO page (id, name, enabled, score) VALUES (1, '雪', FALSE, 42);
         INSERT INTO page (id, name, enabled, score) VALUES (256, NULL, NULL, NULL);
         INSERT INTO page (id, name, enabled, score) VALUES (-9, 'café', TRUE, 42);
         INSERT INTO page (id, name, enabled, score) VALUES (3, '', FALSE, 0);
         BEGIN;
         SAVEPOINT original;
         DELETE FROM page WHERE id = 1;
         UPDATE page SET score = 42 WHERE id = 257;
         INSERT INTO page (id, name, enabled, score) VALUES (9, 'line:two', NULL, -12);",
    )
    .unwrap();
    let check = |sql: &mut SqlEngine| {
        for column in ["id", "score", "enabled", "name"] {
            for direction in ["ASC", "DESC"] {
                let query = format!("SELECT id, name, id FROM page ORDER BY {column} {direction}");
                let full = sql.execute(&format!("{query};")).unwrap();
                let (names, reference) = rows(&full[0]);
                for (limit, offset) in [(0, 3), (2, 0), (2, 2), (4, 1), (27, 0), (2, 2147483647)] {
                    let page = sql
                        .execute(&format!("{query} LIMIT {limit} OFFSET {offset};"))
                        .unwrap();
                    let start = offset.min(reference.len());
                    let end = (start + limit).min(reference.len());
                    assert_eq!(rows(&page[0]), (names, &reference[start..end]));
                }
            }
        }
    };
    check(&mut sql);
    sql.execute("ROLLBACK TO original;").unwrap();
    check(&mut sql);
    sql.execute("UPDATE page SET score = 17 WHERE id = 1; COMMIT;")
        .unwrap();
    drop(sql);
    check(&mut SqlEngine::open(dir.wal()).unwrap());
}

#[test]
fn ranked_pages_bind_empty_results_and_keep_filtered_errors() {
    let dir = TempDir::new("ranked-plans");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    sql.execute("CREATE TABLE t (id INT PRIMARY KEY, label TEXT);")
        .unwrap();
    for query in [
        "SELECT missing FROM t ORDER BY id LIMIT 0;",
        "SELECT * FROM t ORDER BY missing LIMIT 0;",
        "SELECT * FROM t ORDER BY missing LIMIT 2;",
    ] {
        assert!(sql.execute(query).is_err());
    }
    let plan = sql
        .execute("EXPLAIN SELECT * FROM t ORDER BY label DESC LIMIT 2 OFFSET 3;")
        .unwrap();
    assert_eq!(
        plan[0],
        SqlResult::Explain(
            "RankScan(table=T, order=LABEL DESC, limit=5) -> Offset(3) -> Fetch -> Project".into()
        )
    );
    for query in [
        "SELECT id FROM t WHERE id > 0 ORDER BY label LIMIT 1",
        "SELECT id FROM t ORDER BY id",
        "SELECT COUNT(*) AS n FROM t ORDER BY n LIMIT 1",
        "SELECT a.id FROM t AS a JOIN t AS b ON a.id = b.id ORDER BY a.id LIMIT 1",
    ] {
        let plan = sql.execute(&format!("EXPLAIN {query};")).unwrap();
        assert!(matches!(&plan[0], SqlResult::Explain(text) if !text.contains("RankScan")));
    }
    sql.execute("INSERT INTO t (id, label) VALUES (1, 'a');")
        .unwrap();
    assert!(sql
        .execute("SELECT * FROM t WHERE label > 1 ORDER BY id LIMIT 0;")
        .is_err());
}

#[test]
fn ranked_page_cutoff_keeps_bulk_reads_on_one_pass() {
    use std::fmt::Write;
    let dir = TempDir::new("ranked-bulk");
    let mut sql = SqlEngine::open(dir.wal()).unwrap();
    let mut batch =
        String::from("CREATE TABLE logs (id INT PRIMARY KEY, score INT, label TEXT); BEGIN;");
    for id in 0..600 {
        let score = (id * 37) % 23;
        writeln!(
            batch,
            "INSERT INTO logs (id, score, label) VALUES ({id}, {score}, 'tag:{id}');"
        )
        .unwrap();
    }
    batch.push_str("COMMIT;");
    sql.execute(&batch).unwrap();
    let base = "SELECT * FROM logs ORDER BY score DESC";
    let expected = sql.execute(&format!("{base};")).unwrap();
    for (limit, offset) in [(256, 250), (257, 250), (1, 599), (0, 400)] {
        let query = format!("{base} LIMIT {limit} OFFSET {offset};");
        let plan = sql.execute(&format!("EXPLAIN {query}")).unwrap();
        let stage = if limit <= 256 { "RankScan(" } else { "TopN(" };
        assert!(matches!(&plan[0], SqlResult::Explain(text) if text.contains(stage)));
        let actual = sql.execute(&query).unwrap();
        assert_eq!(
            rows(&actual[0]).1,
            &rows(&expected[0]).1[offset..offset + limit]
        );
    }
}
