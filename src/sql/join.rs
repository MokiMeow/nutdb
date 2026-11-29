//! Snapshot joins. Bind columns before reading either input.

use std::collections::HashMap;
use std::mem::size_of;
use std::{fmt, io};

use crate::catalog::{decode_row, load_schema, row_key_for_primary, row_prefix, Schema};
use crate::txn::Transaction;

use super::ast::{Expr, Join, JoinKind, Projection, Select, SelectItem, Value};
use super::executor::{input, matches_filter, txn_error};
use super::plan::format_select_tail;

type Row = Vec<Value>;
const INDEX_MEMO_KEYS: usize = 64;
const INDEX_MEMO_BYTES: usize = 64 * 1024;

pub(super) struct JoinPlan {
    left: Schema,
    right: Schema,
    left_key: usize,
    right_key: usize,
    kind: JoinKind,
    pub(super) scope: Schema,
    pub(super) select: Select,
}

impl JoinPlan {
    pub(super) fn bind(txn: &Transaction, select: &Select, join: &Join) -> io::Result<Self> {
        let left = load_schema(txn, &select.table)?;
        let right = load_schema(txn, &join.table)?;
        let left_name = join.left_alias.as_deref().unwrap_or(&select.table);
        let right_name = join.right_alias.as_deref().unwrap_or(&join.table);
        if left_name == right_name {
            return Err(input(
                "sql: JOIN inputs must have distinct names or aliases",
            ));
        }
        let mut scope = Schema {
            name: String::new(),
            columns: Vec::new(),
        };
        for (input, qualifier) in [(&left, left_name), (&right, right_name)] {
            scope
                .columns
                .extend(input.columns.iter().cloned().map(|mut column| {
                    column.name = format!("{qualifier}.{}", column.name);
                    column
                }));
        }

        let first = resolve(&scope, &join.operands.0)?;
        let second = resolve(&scope, &join.operands.1)?;
        let left_width = left.columns.len();
        let (left_key, combined_right_key) = match (first < left_width, second < left_width) {
            (true, false) => (first, second),
            (false, true) => (second, first),
            _ => return Err(input("sql: JOIN requires one column from each input")),
        };
        if scope.columns[left_key].data_type != scope.columns[combined_right_key].data_type {
            return Err(input("sql: JOIN columns have different types"));
        }

        let mut select = select.clone();
        bind_columns(&scope, &mut select)?;
        Ok(Self {
            left,
            right,
            left_key,
            right_key: combined_right_key - left_width,
            kind: join.kind,
            scope,
            select,
        })
    }

    pub(super) fn visit(
        &self,
        txn: &Transaction,
        mut visit: impl FnMut(Row) -> io::Result<()>,
    ) -> io::Result<()> {
        let unmatched = vec![Value::Null; self.right.columns.len()];
        let mut emit = |row: Row| -> io::Result<()> {
            if matches_filter(self.select.filter.as_ref(), &row, &self.scope)? {
                visit(row)?;
            }
            Ok(())
        };

        if self.uses_index() {
            // One statement reads one snapshot and overlay, so lookup misses
            // are stable too. Stop learning new keys at either cache limit.
            let mut memo: HashMap<Value, Option<Row>> = HashMap::new();
            let mut bytes_left = INDEX_MEMO_BYTES;
            return txn
                .visit_prefix_with_lookup(&row_prefix(&self.left.name), |_, encoded, lookup| {
                    let mut row = decode_row(encoded, &self.left)?;
                    let primary = &row[self.left_key];
                    if *primary != Value::Null {
                        if let Some(cached) = memo.get(primary) {
                            if let Some(right) = cached {
                                row.extend(right.iter().cloned());
                                return emit(row);
                            }
                        } else {
                            let key = row_key_for_primary(&self.right, primary)?;
                            let right = lookup
                                .get(&key)
                                .map(|encoded| decode_row(encoded, &self.right))
                                .transpose()?;
                            if memo.len() < INDEX_MEMO_KEYS {
                                let bytes = memo_bytes(primary, right.as_ref());
                                if bytes <= bytes_left {
                                    bytes_left -= bytes;
                                    memo.insert(primary.clone(), right.clone());
                                }
                            }
                            if let Some(right) = right {
                                row.extend(right);
                                return emit(row);
                            }
                        }
                    }
                    if self.kind == JoinKind::Left {
                        row.extend(unmatched.iter().cloned());
                        emit(row)?;
                    }
                    Ok(())
                })
                .map_err(txn_error);
        }

        let mut buckets: HashMap<Value, Vec<Row>> = HashMap::new();
        txn.visit_prefix(&row_prefix(&self.right.name), |_, encoded| {
            let row = decode_row(encoded, &self.right)?;
            let key = &row[self.right_key];
            if *key != Value::Null {
                buckets.entry(key.clone()).or_default().push(row);
            }
            Ok(())
        })
        .map_err(txn_error)?;

        txn.visit_prefix(&row_prefix(&self.left.name), |_, encoded| {
            let row = decode_row(encoded, &self.left)?;
            if let Some(matches) = buckets.get(&row[self.left_key]) {
                for right in matches {
                    emit(row.iter().chain(right).cloned().collect())?;
                }
            } else if self.kind == JoinKind::Left {
                emit(row.into_iter().chain(unmatched.iter().cloned()).collect())?;
            }
            Ok(())
        })
        .map_err(txn_error)
    }

    fn uses_index(&self) -> bool {
        self.right.columns[self.right_key].primary_key
    }
}

fn memo_bytes(key: &Value, row: Option<&Row>) -> usize {
    let text_bytes = |value: &Value| match value {
        Value::Text(text) => text.len(),
        _ => 0,
    };
    let bytes = text_bytes(key);
    if let Some(row) = row {
        row.iter().fold(
            bytes.saturating_add(row.len().saturating_mul(size_of::<Value>())),
            |total, value| total.saturating_add(text_bytes(value)),
        )
    } else {
        bytes
    }
}

impl fmt::Display for JoinPlan {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.kind {
            JoinKind::Inner => "INNER",
            JoinKind::Left => "LEFT",
        };
        let operator = if self.uses_index() {
            "IndexJoin"
        } else {
            "HashJoin"
        };
        write!(
            formatter,
            "{operator}(kind={kind}, left={}, right={}, on={}={})",
            self.left.name,
            self.right.name,
            self.scope.columns[self.left_key].name,
            self.scope.columns[self.left.columns.len() + self.right_key].name
        )?;
        format_select_tail(&self.select, formatter)
    }
}

fn resolve(scope: &Schema, name: &str) -> io::Result<usize> {
    if name.contains('.') {
        return scope
            .column_index(name)
            .ok_or_else(|| input(&format!("sql: unknown JOIN column '{name}'")));
    }
    let mut matches = scope.columns.iter().enumerate().filter(|(_, column)| {
        column
            .name
            .split_once('.')
            .is_some_and(|(_, candidate)| candidate == name)
    });
    let (index, _) = matches
        .next()
        .ok_or_else(|| input(&format!("sql: unknown JOIN column '{name}'")))?;
    if matches.next().is_some() {
        return Err(input(&format!("sql: ambiguous JOIN column '{name}'")));
    }
    Ok(index)
}

fn bind_columns(scope: &Schema, select: &mut Select) -> io::Result<()> {
    let qualify = |name: &mut String| -> io::Result<()> {
        name.clone_from(&scope.columns[resolve(scope, name)?].name);
        Ok(())
    };
    if let Some(filter) = &mut select.filter {
        bind_expr(filter, &qualify)?;
    }
    for name in &mut select.group_by {
        qualify(name)?;
    }
    let mut aliases = Vec::new();
    match &mut select.projection {
        Projection::All => {}
        Projection::Columns(names) => {
            for name in names {
                qualify(name)?;
            }
        }
        Projection::Aggregates(items) => {
            for item in items {
                match item {
                    SelectItem::Column(name) => qualify(name)?,
                    SelectItem::Aggregate { column, alias, .. } => {
                        if let Some(name) = column {
                            qualify(name)?;
                        }
                        if let Some(alias) = alias {
                            aliases.push(alias.as_str());
                        }
                    }
                }
            }
        }
    }
    if let Some((column, _)) = &mut select.order_by {
        if !aliases.contains(&column.as_str()) {
            qualify(column)?;
        }
    }
    Ok(())
}

fn bind_expr(expr: &mut Expr, qualify: &impl Fn(&mut String) -> io::Result<()>) -> io::Result<()> {
    match expr {
        Expr::Column(name) => qualify(name),
        Expr::Not(expr) | Expr::IsNull { expr, .. } => bind_expr(expr, qualify),
        Expr::Literal(_) => Ok(()),
        Expr::Binary { left, right, .. } => {
            bind_expr(left, qualify)?;
            bind_expr(right, qualify)
        }
    }
}
