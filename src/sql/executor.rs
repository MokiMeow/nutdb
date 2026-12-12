//! SQL execution over [`crate::txn::MvccStore`].
//!
//! Scans and joins deliver each matching row directly to the selection operator.
//! Full sorts materialize their input. A sort with LIMIT keeps a bounded heap
//! fed directly by the MVCC scan.
//! Parsing or data-statement errors make an explicit transaction rollback-only.
//! This prevents a partially applied statement from becoming durable through a
//! later `COMMIT`.

use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashSet};
use std::io;
use std::path::Path;

use crate::catalog::{
    check_type, decode_column, decode_row, encode_row, load_schema, row_key, row_key_for_primary,
    row_prefix, save_schema, Schema,
};
use crate::txn::{MvccStore, Transaction, TxnError};

use super::aggregate::GroupedQuery;
use super::ast::{
    BinaryOp, ConflictAction, ConflictClause, ConflictValue, Expr, Projection, Select, SqlResult,
    Statement, Value,
};
use super::join::JoinPlan;
use super::parser::parse;
use super::plan::{plan_access, plan_select, window_size, Access, Plan};

type Row = Vec<Value>;

pub struct SqlEngine {
    store: MvccStore,
    active: Option<ExplicitTransaction>,
}

struct ExplicitTransaction {
    txn: Transaction,
    failed: bool,
}

impl SqlEngine {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        Ok(Self {
            store: MvccStore::open(path)?,
            active: None,
        })
    }

    /// Parse the entire batch, then execute statements until the first error.
    /// A parse or data-statement error in an explicit transaction requires a
    /// separate `ROLLBACK` or `ROLLBACK TO` before other statements.
    pub fn execute(&mut self, source: &str) -> io::Result<Vec<SqlResult>> {
        let result = self.execute_batch(source);
        if result.is_err() {
            // Both parsing and execution errors must poison the transaction:
            // earlier statements or rows may already have appended WAL writes.
            if let Some(active) = self.active.as_mut() {
                active.failed = true;
            }
        }
        result
    }

    fn execute_batch(&mut self, source: &str) -> io::Result<Vec<SqlResult>> {
        let statements = parse(source)?;
        let mut results = Vec::with_capacity(statements.len());
        for statement in statements {
            results.push(self.execute_statement(statement)?);
        }
        Ok(results)
    }

    fn execute_statement(&mut self, statement: Statement) -> io::Result<SqlResult> {
        if self.active.as_ref().is_some_and(|active| active.failed)
            && !matches!(statement, Statement::Rollback | Statement::RollbackTo(_))
        {
            return Err(input("sql: transaction is aborted; ROLLBACK required"));
        }
        match statement {
            Statement::Begin => {
                if self.active.is_some() {
                    return Err(input("sql: transaction already active"));
                }
                self.active = Some(ExplicitTransaction {
                    txn: self.store.begin().map_err(txn_error)?,
                    failed: false,
                });
                Ok(SqlResult::Begun)
            }
            Statement::Commit => {
                let active = self
                    .active
                    .take()
                    .ok_or_else(|| input("sql: no active transaction"))?;
                active.txn.commit().map_err(txn_error)?;
                Ok(SqlResult::Committed)
            }
            Statement::Rollback => {
                let active = self
                    .active
                    .take()
                    .ok_or_else(|| input("sql: no active transaction"))?;
                active.txn.abort().map_err(txn_error)?;
                Ok(SqlResult::RolledBack)
            }
            Statement::Savepoint(name) => {
                self.explicit_transaction()?
                    .txn
                    .savepoint(&name)
                    .map_err(txn_error)?;
                Ok(SqlResult::Saved(name))
            }
            Statement::RollbackTo(name) => {
                let active = self.explicit_transaction()?;
                active.txn.rollback_to(&name).map_err(txn_error)?;
                active.failed = false;
                Ok(SqlResult::RolledBackTo(name))
            }
            Statement::Release(name) => {
                self.explicit_transaction()?
                    .txn
                    .release_savepoint(&name)
                    .map_err(txn_error)?;
                Ok(SqlResult::Released(name))
            }
            Statement::Select(select) => self.with_snapshot(|txn| select_rows(txn, &select)),
            Statement::Explain(select) => self.with_snapshot(|txn| explain_select(txn, &select)),
            Statement::ExplainMutation(mutation) => {
                self.with_snapshot(|txn| explain_mutation(txn, *mutation))
            }
            other => self.with_transaction(|txn| execute_data(txn, other)),
        }
    }

    fn explicit_transaction(&mut self) -> io::Result<&mut ExplicitTransaction> {
        self.active
            .as_mut()
            .ok_or_else(|| input("sql: no active transaction"))
    }

    fn with_transaction<T>(
        &mut self,
        operation: impl FnOnce(&mut Transaction) -> io::Result<T>,
    ) -> io::Result<T> {
        if let Some(active) = self.active.as_mut() {
            return operation(&mut active.txn);
        }
        let mut txn = self.store.begin().map_err(txn_error)?;
        match operation(&mut txn) {
            Ok(result) => {
                txn.commit().map_err(txn_error)?;
                Ok(result)
            }
            Err(error) => {
                let _ = txn.abort();
                Err(error)
            }
        }
    }

    fn with_snapshot<T>(&self, read: impl FnOnce(&Transaction) -> io::Result<T>) -> io::Result<T> {
        if let Some(active) = &self.active {
            return read(&active.txn);
        }
        self.store.with_snapshot(read).map_err(txn_error)?
    }
}

fn execute_data(txn: &mut Transaction, statement: Statement) -> io::Result<SqlResult> {
    let (statement, returning) = split_returning(statement);
    let returning = returning.as_ref();
    match statement {
        Statement::CreateTable { table, columns } => {
            let schema = Schema {
                name: table.clone(),
                columns,
            };
            schema.validate()?;
            if txn
                .get(&crate::catalog::catalog_key(&table))
                .map_err(txn_error)?
                .is_some()
            {
                return Err(input(&format!("sql: table '{table}' already exists")));
            }
            save_schema(txn, &schema)?;
            Ok(SqlResult::Affected(0))
        }
        Statement::Insert {
            table,
            columns,
            values,
        } => insert(txn, &table, columns, values, None, returning),
        Statement::Upsert {
            table,
            columns,
            values,
            conflict,
        } => insert(txn, &table, columns, values, Some(conflict), returning),
        Statement::Update {
            table,
            assignments,
            filter,
        } => update(txn, &table, assignments, filter, returning),
        Statement::Delete { table, filter } => delete(txn, &table, filter, returning),
        Statement::Returning { .. } => Err(input("sql: nested RETURNING clause")),
        Statement::Begin
        | Statement::Commit
        | Statement::Rollback
        | Statement::Savepoint(_)
        | Statement::RollbackTo(_)
        | Statement::Release(_)
        | Statement::Select(_)
        | Statement::Explain(_)
        | Statement::ExplainMutation(_) => Err(input("sql: internal transaction dispatch error")),
    }
}

fn explain_select(txn: &Transaction, select: &Select) -> io::Result<SqlResult> {
    if let Some(join) = &select.join {
        let plan = JoinPlan::bind(txn, select, join)?;
        if plan.select.is_grouped() {
            GroupedQuery::bind(&plan.select, &plan.scope)?;
        }
        return Ok(SqlResult::Explain(plan.to_string()));
    }
    let schema = load_schema(txn, &select.table)?;
    validate_filter(select.filter.as_ref(), &schema)?;
    if select.is_grouped() {
        GroupedQuery::bind(select, &schema)?;
    }
    Ok(SqlResult::Explain(plan_select(select, &schema).to_string()))
}

fn split_returning(statement: Statement) -> (Statement, Option<Projection>) {
    match statement {
        Statement::Returning {
            mutation,
            projection,
        } => (*mutation, Some(projection)),
        statement => (statement, None),
    }
}

fn explain_mutation(txn: &Transaction, mutation: Statement) -> io::Result<SqlResult> {
    let (mutation, returning) = split_returning(mutation);
    let (schema, filter, operation) = match mutation {
        Statement::Update {
            table,
            assignments,
            filter,
        } => {
            let schema = load_schema(txn, &table)?;
            bind_assignments(assignments, &schema)?;
            (schema, filter, "Update")
        }
        Statement::Delete { table, filter } => (load_schema(txn, &table)?, filter, "Delete"),
        _ => return Err(input("sql: EXPLAIN mutation requires UPDATE or DELETE")),
    };
    if let Some(projected) = &returning {
        projection(&schema, projected)?;
    }
    let access = mutation_access(filter.as_ref(), &schema)?;
    let scan = access.describe(&schema.name);
    let filter_stage = if filter.is_some() { " -> Filter" } else { "" };
    let returning_stage = if returning.is_some() {
        " -> Returning"
    } else {
        ""
    };
    Ok(SqlResult::Explain(format!(
        "{scan}{filter_stage} -> {operation}{returning_stage}"
    )))
}

struct MutationOutput {
    projection: Option<(Vec<String>, Vec<usize>)>,
    rows: Vec<Row>,
    affected: usize,
}

impl MutationOutput {
    fn bind(schema: &Schema, returning: Option<&Projection>) -> io::Result<Self> {
        Ok(Self {
            projection: returning
                .map(|columns| projection(schema, columns))
                .transpose()?,
            rows: Vec::new(),
            affected: 0,
        })
    }

    fn record(&mut self, row: &[Value]) {
        self.affected += 1;
        if let Some((_, indexes)) = &self.projection {
            self.rows
                .push(indexes.iter().map(|index| row[*index].clone()).collect());
        }
    }

    fn finish(self) -> SqlResult {
        match self.projection {
            Some((columns, _)) => SqlResult::Rows {
                columns,
                rows: self.rows,
            },
            None => SqlResult::Affected(self.affected),
        }
    }
}

fn insert(
    txn: &mut Transaction,
    table: &str,
    columns: Vec<String>,
    values: Vec<Value>,
    conflict: Option<ConflictClause>,
    returning: Option<&Projection>,
) -> io::Result<SqlResult> {
    let schema = load_schema(txn, table)?;
    let mut output = MutationOutput::bind(&schema, returning)?;
    if columns.len() != values.len() {
        return Err(input("sql: INSERT column/value count mismatch"));
    }
    let mut row = vec![Value::Null; schema.columns.len()];
    let mut assigned = vec![false; schema.columns.len()];
    for (column, value) in columns.into_iter().zip(values) {
        let index = schema
            .column_index(&column)
            .ok_or_else(|| input(&format!("sql: unknown column '{column}'")))?;
        if assigned[index] {
            return Err(input("sql: duplicate INSERT column"));
        }
        check_type(&value, &schema.columns[index].data_type)?;
        row[index] = value;
        assigned[index] = true;
    }
    let key = row_key(&schema, &row)?;
    let conflict = bind_conflict(conflict, &schema, &row)?;
    match txn.get(&key).map_err(txn_error)? {
        None => {
            txn.set(key, encode_row(&row)).map_err(txn_error)?;
            output.record(&row);
        }
        Some(encoded) => match conflict {
            BoundConflict::Error => return Err(input("sql: duplicate primary key")),
            BoundConflict::Ignore => {}
            BoundConflict::Update(assignments) => {
                let mut existing = decode_row(&encoded, &schema)?;
                for (index, value) in assignments {
                    existing[index] = value;
                }
                let new_key = row_key(&schema, &existing)?;
                if new_key != key && txn.get(&new_key).map_err(txn_error)?.is_some() {
                    return Err(input("sql: duplicate primary key"));
                }
                write_updated_row(txn, key, new_key, &existing)?;
                output.record(&existing);
            }
        },
    }
    Ok(output.finish())
}

enum BoundConflict {
    Error,
    Ignore,
    Update(Vec<(usize, Value)>),
}

fn bind_conflict(
    conflict: Option<ConflictClause>,
    schema: &Schema,
    proposed: &[Value],
) -> io::Result<BoundConflict> {
    let Some(conflict) = conflict else {
        return Ok(BoundConflict::Error);
    };
    if let Some(target) = conflict.target {
        if require_column(schema, &target)? != schema.primary_index() {
            return Err(input("sql: ON CONFLICT target must be the primary key"));
        }
    }
    let ConflictAction::Update(assignments) = conflict.action else {
        return Ok(BoundConflict::Ignore);
    };
    let mut assigned = HashSet::new();
    let assignments = assignments
        .into_iter()
        .map(|(column, expression)| {
            let index = require_column(schema, &column)?;
            let data_type = &schema.columns[index].data_type;
            if !assigned.insert(index) {
                return Err(input("sql: duplicate ON CONFLICT assignment"));
            }
            let value = match expression {
                ConflictValue::Literal(value) => value,
                ConflictValue::Excluded(column) => {
                    let source = require_column(schema, &column)?;
                    if &schema.columns[source].data_type != data_type {
                        return Err(input("sql: EXCLUDED column has the wrong type"));
                    }
                    proposed[source].clone()
                }
            };
            check_type(&value, data_type)?;
            Ok((index, value))
        })
        .collect::<io::Result<_>>()?;
    Ok(BoundConflict::Update(assignments))
}

fn select_rows(txn: &Transaction, select: &Select) -> io::Result<SqlResult> {
    if let Some(join) = &select.join {
        let plan = JoinPlan::bind(txn, select, join)?;
        return execute_selection(&plan.select, &plan.scope, |visit| plan.visit(txn, visit));
    }
    let schema = load_schema(txn, &select.table)?;
    validate_filter(select.filter.as_ref(), &schema)?;
    let plan = plan_select(select, &schema);
    if let Some((column, ascending, capacity)) = plan.rank_at_scan() {
        let index = order_index(&schema, column)?;
        let mut top = TopRows::new(ascending, capacity);
        if capacity > 0 {
            txn.visit_prefix(&row_prefix(&schema.name), |key, encoded| {
                top.offer(decode_column(encoded, &schema, index)?, || key.to_owned());
                Ok(())
            })
            .map_err(txn_error)?;
        }
        // Never re-enter the store inside visit_prefix. The transaction pins
        // this snapshot and its private writes across the two read phases.
        let mut rows = Vec::new();
        for key in top.sorted().skip(select.offset) {
            let encoded = txn.get(&key).map_err(txn_error)?.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "sql: ranked row missing from snapshot",
                )
            })?;
            rows.push(decode_row(&encoded, &schema)?);
        }
        return project_rows(&schema, &select.projection, rows);
    }
    if plan.counts_at_scan() {
        // Bind first so ORDER BY aliases are checked even on empty inputs.
        let grouped = GroupedQuery::bind(select, &schema)?;
        let mut count = 0_i64;
        txn.visit_prefix(&row_prefix(&schema.name), |_, _| {
            count = count
                .checked_add(1)
                .ok_or_else(|| input("sql: COUNT overflow"))?;
            Ok(())
        })
        .map_err(txn_error)?;
        return grouped.finish_count(count);
    }
    if plan.pages_at_scan() {
        let mut page = Vec::new();
        txn.visit_prefix_page(
            &row_prefix(&schema.name),
            select.offset,
            select.limit.unwrap_or(usize::MAX),
            |_, encoded, _| {
                page.push(decode_row(encoded, &schema)?);
                Ok(())
            },
        )
        .map_err(txn_error)?;
        return project_rows(&schema, &select.projection, page);
    }
    execute_selection(select, &schema, |visit| {
        visit_matching_rows(txn, &schema, &plan, visit)
    })
}

fn order_index(schema: &Schema, column: &str) -> io::Result<usize> {
    schema
        .column_index(column)
        .ok_or_else(|| input(&format!("sql: unknown ORDER BY column '{column}'")))
}

fn execute_selection(
    select: &Select,
    schema: &Schema,
    visit: impl FnOnce(&mut dyn FnMut(Row) -> io::Result<()>) -> io::Result<()>,
) -> io::Result<SqlResult> {
    if select.is_grouped() {
        let mut grouped = GroupedQuery::bind(select, schema)?;
        visit(&mut |row| grouped.push(&row))?;
        return grouped.finish();
    }
    let order = select
        .order_by
        .as_ref()
        .map(|(column, ascending)| order_index(schema, column).map(|index| (index, *ascending)))
        .transpose()?;
    if let (Some((index, ascending)), Some(limit)) = (order, select.limit) {
        let mut top = TopRows::new(ascending, window_size(limit, select.offset));
        visit(&mut |row| {
            // Even a zero limit must still visit and evaluate all predicates.
            if limit > 0 {
                top.offer(row[index].clone(), || row);
            }
            Ok(())
        })?;
        let materialized = top.sorted().skip(select.offset).collect();
        return project_rows(schema, &select.projection, materialized);
    }
    let mut rows = Vec::new();
    // Only unordered scans can discard the prefix before sorting.
    let mut skip = if order.is_none() { select.offset } else { 0 };
    visit(&mut |row| {
        if skip > 0 {
            skip -= 1;
        } else if select.limit.is_none_or(|limit| rows.len() < limit) {
            rows.push(row);
        }
        Ok(())
    })?;
    if let Some((index, ascending)) = order {
        rows.sort_by(|left, right| {
            let order = compare_for_sort(&left[index], &right[index]);
            if ascending {
                order
            } else {
                order.reverse()
            }
        });
        rows.drain(..select.offset.min(rows.len()));
    }
    project_rows(schema, &select.projection, rows)
}

fn project_rows(
    schema: &Schema,
    columns: &Projection,
    materialized: Vec<Row>,
) -> io::Result<SqlResult> {
    let (names, indexes) = projection(schema, columns)?;
    if matches!(columns, Projection::All) {
        return Ok(SqlResult::Rows {
            columns: names,
            rows: materialized,
        });
    }
    let rows = materialized
        .into_iter()
        .map(|row| indexes.iter().map(|index| row[*index].clone()).collect())
        .collect();
    Ok(SqlResult::Rows {
        columns: names,
        rows,
    })
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum SortKey {
    Ascending(Value),
    Descending(Reverse<Value>),
}

// Use the same stable ordering for full rows and deferred row keys.
// The ordinal is unique, so comparisons never depend on the payload.
struct TopRows<T> {
    heap: BinaryHeap<(SortKey, usize, T)>,
    ascending: bool,
    capacity: usize,
    ordinal: usize,
}

impl<T: Ord> TopRows<T> {
    fn new(ascending: bool, capacity: usize) -> Self {
        Self {
            heap: BinaryHeap::new(),
            ascending,
            capacity,
            ordinal: 0,
        }
    }

    fn offer(&mut self, value: Value, payload: impl FnOnce() -> T) {
        let key = if self.ascending {
            SortKey::Ascending(value)
        } else {
            SortKey::Descending(Reverse(value))
        };
        let ordinal = self.ordinal;
        self.ordinal += 1;
        if self.heap.len() < self.capacity {
            self.heap.push((key, ordinal, payload()));
        } else if let Some(mut worst) = self.heap.peek_mut() {
            // A tie always loses to the earlier row. Allocate a row key
            // only when the candidate will actually enter the heap.
            if key < worst.0 {
                *worst = (key, ordinal, payload());
            }
        }
    }

    fn sorted(self) -> impl Iterator<Item = T> {
        self.heap
            .into_sorted_vec()
            .into_iter()
            .map(|(_, _, payload)| payload)
    }
}

fn visit_matching_rows(
    txn: &Transaction,
    schema: &Schema,
    plan: &Plan,
    mut visit: impl FnMut(Row) -> io::Result<()>,
) -> io::Result<()> {
    visit_accessed_rows(txn, schema, &plan.access, |_, encoded| {
        let row = decode_row(encoded, schema)?;
        if matches_filter(plan.select.filter.as_ref(), &row, schema)? {
            visit(row)?;
        }
        Ok(())
    })
}

fn bind_assignments(
    assignments: Vec<(String, Value)>,
    schema: &Schema,
) -> io::Result<Vec<(usize, Value)>> {
    assignments
        .into_iter()
        .map(|(column, value)| {
            let index = require_column(schema, &column)?;
            check_type(&value, &schema.columns[index].data_type)?;
            Ok((index, value))
        })
        .collect()
}

fn mutation_access(filter: Option<&Expr>, schema: &Schema) -> io::Result<Access> {
    validate_filter(filter, schema)?;
    let access = plan_access(filter, schema);
    if let Access::PrimaryKey(value) = &access {
        // The scan retains the original comparison diagnostic on visible rows.
        if check_type(value, &schema.columns[schema.primary_index()].data_type).is_err() {
            return Ok(Access::FullScan);
        }
    }
    Ok(access)
}

fn update(
    txn: &mut Transaction,
    table: &str,
    assignments: Vec<(String, Value)>,
    filter: Option<Expr>,
    returning: Option<&Projection>,
) -> io::Result<SqlResult> {
    let schema = load_schema(txn, table)?;
    let mut output = MutationOutput::bind(&schema, returning)?;
    let assignments = bind_assignments(assignments, &schema)?;
    let access = mutation_access(filter.as_ref(), &schema)?;
    let mut changes = Vec::new();
    let mut new_keys = HashSet::new();
    visit_accessed_rows(txn, &schema, &access, |old_key, encoded| {
        let mut row = decode_row(encoded, &schema)?;
        if !matches_filter(filter.as_ref(), &row, &schema)? {
            return Ok(());
        }
        for (index, value) in &assignments {
            row[*index] = value.clone();
        }
        let new_key = row_key(&schema, &row)?;
        if new_key != old_key && !new_keys.insert(new_key.clone()) {
            return Err(input("sql: duplicate primary key"));
        }
        changes.push((old_key.to_owned(), new_key, row));
        Ok(())
    })?;
    for key in &new_keys {
        if txn.get(key).map_err(txn_error)?.is_some() {
            return Err(input("sql: duplicate primary key"));
        }
    }
    // Semantic failures have been checked before appending any row record.
    for (old_key, new_key, row) in changes {
        write_updated_row(txn, old_key, new_key, &row)?;
        output.record(&row);
    }
    Ok(output.finish())
}

fn write_updated_row(
    txn: &mut Transaction,
    old_key: String,
    new_key: String,
    row: &[Value],
) -> io::Result<()> {
    if new_key != old_key {
        txn.delete(old_key).map_err(txn_error)?;
    }
    txn.set(new_key, encode_row(row)).map_err(txn_error)
}

fn delete(
    txn: &mut Transaction,
    table: &str,
    filter: Option<Expr>,
    returning: Option<&Projection>,
) -> io::Result<SqlResult> {
    let schema = load_schema(txn, table)?;
    let mut output = MutationOutput::bind(&schema, returning)?;
    let access = mutation_access(filter.as_ref(), &schema)?;
    let mut keys = Vec::new();
    visit_accessed_rows(txn, &schema, &access, |key, encoded| {
        let row = decode_row(encoded, &schema)?;
        if matches_filter(filter.as_ref(), &row, &schema)? {
            keys.push(key.to_owned());
            output.record(&row);
        }
        Ok(())
    })?;
    for key in keys {
        txn.delete(key).map_err(txn_error)?;
    }
    Ok(output.finish())
}

fn visit_accessed_rows(
    txn: &Transaction,
    schema: &Schema,
    access: &Access,
    mut visit: impl FnMut(&str, &str) -> io::Result<()>,
) -> io::Result<()> {
    match access {
        Access::FullScan => txn
            .visit_prefix(&row_prefix(&schema.name), visit)
            .map_err(txn_error),
        Access::PrimaryKey(value) if *value == Value::Null => Ok(()),
        Access::PrimaryKey(value) => {
            let key = row_key_for_primary(schema, value)?;
            if let Some(encoded) = txn.get(&key).map_err(txn_error)? {
                visit(&key, &encoded)?;
            }
            Ok(())
        }
    }
}

fn projection(schema: &Schema, projection: &Projection) -> io::Result<(Vec<String>, Vec<usize>)> {
    match projection {
        Projection::Aggregates(_) => Err(input("sql: aggregate projection requires grouping")),
        Projection::All => Ok((
            schema
                .columns
                .iter()
                .map(|column| column.name.clone())
                .collect(),
            (0..schema.columns.len()).collect(),
        )),
        Projection::Columns(columns) => {
            let indexes: io::Result<Vec<usize>> = columns
                .iter()
                .map(|column| {
                    schema
                        .column_index(column)
                        .ok_or_else(|| input(&format!("sql: unknown column '{column}'")))
                })
                .collect();
            Ok((columns.clone(), indexes?))
        }
    }
}

pub(super) fn matches_filter(
    filter: Option<&Expr>,
    row: &[Value],
    schema: &Schema,
) -> io::Result<bool> {
    let Some(filter) = filter else {
        return Ok(true);
    };
    Ok(eval(filter, row, schema)? == Value::Boolean(true))
}

fn require_column(schema: &Schema, column: &str) -> io::Result<usize> {
    schema
        .column_index(column)
        .ok_or_else(|| input(&format!("sql: unknown column '{column}'")))
}

fn validate_filter(filter: Option<&Expr>, schema: &Schema) -> io::Result<()> {
    match filter {
        Some(Expr::Column(column)) => require_column(schema, column).map(|_| ()),
        Some(Expr::Not(expr) | Expr::IsNull { expr, .. }) => validate_filter(Some(expr), schema),
        Some(Expr::Binary { left, right, .. }) => {
            validate_filter(Some(left), schema)?;
            validate_filter(Some(right), schema)
        }
        Some(Expr::Literal(_)) | None => Ok(()),
    }
}

fn eval(expr: &Expr, row: &[Value], schema: &Schema) -> io::Result<Value> {
    match expr {
        Expr::Literal(value) => Ok(value.clone()),
        Expr::Not(expr) => match eval(expr, row, schema)? {
            Value::Boolean(value) => Ok(Value::Boolean(!value)),
            Value::Null => Ok(Value::Null),
            _ => Err(input("sql: NOT expects a boolean value")),
        },
        Expr::IsNull { expr, negated } => {
            let is_null = eval(expr, row, schema)? == Value::Null;
            Ok(Value::Boolean(is_null != *negated))
        }
        Expr::Column(column) => Ok(row[require_column(schema, column)?].clone()),
        Expr::Binary { op, left, right } => {
            let left = eval(left, row, schema)?;
            let right = eval(right, row, schema)?;
            match op {
                BinaryOp::And => logic_and(left, right),
                BinaryOp::Or => logic_or(left, right),
                _ => compare(*op, left, right),
            }
        }
    }
}

fn compare(op: BinaryOp, left: Value, right: Value) -> io::Result<Value> {
    if left == Value::Null || right == Value::Null {
        return Ok(Value::Null);
    }
    let order = match (&left, &right) {
        (Value::Integer(a), Value::Integer(b)) => a.cmp(b),
        (Value::Text(a), Value::Text(b)) => a.cmp(b),
        (Value::Boolean(a), Value::Boolean(b)) => a.cmp(b),
        _ => return Err(input("sql: cannot compare different types")),
    };
    let result = match op {
        BinaryOp::Eq => order == Ordering::Equal,
        BinaryOp::Ne => order != Ordering::Equal,
        BinaryOp::Lt => order == Ordering::Less,
        BinaryOp::Le => order != Ordering::Greater,
        BinaryOp::Gt => order == Ordering::Greater,
        BinaryOp::Ge => order != Ordering::Less,
        BinaryOp::And | BinaryOp::Or => unreachable!("handled above"),
    };
    Ok(Value::Boolean(result))
}

fn logic_and(left: Value, right: Value) -> io::Result<Value> {
    match (truth(left)?, truth(right)?) {
        (Some(false), _) | (_, Some(false)) => Ok(Value::Boolean(false)),
        (Some(true), Some(true)) => Ok(Value::Boolean(true)),
        _ => Ok(Value::Null),
    }
}

fn logic_or(left: Value, right: Value) -> io::Result<Value> {
    match (truth(left)?, truth(right)?) {
        (Some(true), _) | (_, Some(true)) => Ok(Value::Boolean(true)),
        (Some(false), Some(false)) => Ok(Value::Boolean(false)),
        _ => Ok(Value::Null),
    }
}

fn truth(value: Value) -> io::Result<Option<bool>> {
    match value {
        Value::Boolean(value) => Ok(Some(value)),
        Value::Null => Ok(None),
        _ => Err(input("sql: AND/OR expects boolean values")),
    }
}

fn compare_for_sort(left: &Value, right: &Value) -> Ordering {
    match (left, right) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Less,
        (_, Value::Null) => Ordering::Greater,
        _ => left.cmp(right),
    }
}

pub(super) fn txn_error(error: TxnError) -> io::Error {
    match error {
        TxnError::Io(error) => error,
        other => input(&other.to_string()),
    }
}

pub(super) fn input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
