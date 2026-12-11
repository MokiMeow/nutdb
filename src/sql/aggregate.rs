//! Group rows directly from the snapshot scan and retain only aggregate state.

use std::collections::BTreeMap;
use std::io;

use crate::catalog::Schema;

use super::ast::{Aggregate, DataType, Projection, Select, SelectItem, SqlResult, Value};

pub(super) struct GroupedQuery {
    key_indexes: Vec<usize>,
    fields: Vec<Field>,
    columns: Vec<String>,
    order: Option<(usize, bool)>,
    limit: Option<usize>,
    offset: usize,
    groups: BTreeMap<Vec<Value>, Vec<Cell>>,
}

#[derive(Clone, Copy)]
enum Field {
    Key(usize),
    Measure(Aggregate, Option<usize>),
}

enum Cell {
    Value(Value),
    Sum(Option<i128>),
}

impl GroupedQuery {
    pub(super) fn bind(select: &Select, schema: &Schema) -> io::Result<Self> {
        let key_indexes = select
            .group_by
            .iter()
            .map(|name| source_index(schema, name))
            .collect::<io::Result<Vec<_>>>()?;
        let items = match &select.projection {
            Projection::All => schema
                .columns
                .iter()
                .map(|column| SelectItem::Column(column.name.clone()))
                .collect(),
            Projection::Columns(names) => names.iter().cloned().map(SelectItem::Column).collect(),
            Projection::Aggregates(items) => items.clone(),
        };
        let mut fields = Vec::new();
        let mut columns = Vec::new();
        for item in items {
            match item {
                SelectItem::Column(name) => {
                    source_index(schema, &name)?;
                    let position = select
                        .group_by
                        .iter()
                        .position(|key| key == &name)
                        .ok_or_else(|| {
                            invalid(format!("sql: column '{name}' must appear in GROUP BY"))
                        })?;
                    columns.push(name);
                    fields.push(Field::Key(position));
                }
                SelectItem::Aggregate {
                    kind,
                    column,
                    alias,
                } => {
                    let index = column
                        .as_deref()
                        .map(|name| source_index(schema, name))
                        .transpose()?;
                    if kind == Aggregate::Sum
                        && !matches!(index, Some(i) if schema.columns[i].data_type == DataType::Integer)
                    {
                        return Err(invalid("sql: SUM requires an integer column"));
                    }
                    columns.push(alias.unwrap_or_else(|| {
                        format!(
                            "{}({})",
                            match kind {
                                Aggregate::Count => "COUNT",
                                Aggregate::Sum => "SUM",
                                Aggregate::Min => "MIN",
                                Aggregate::Max => "MAX",
                            },
                            column.as_deref().unwrap_or("*")
                        )
                    }));
                    fields.push(Field::Measure(kind, index));
                }
            }
        }
        let order = select
            .order_by
            .as_ref()
            .map(|(name, ascending)| {
                let mut matches = columns
                    .iter()
                    .enumerate()
                    .filter(|(_, column)| *column == name);
                let (index, _) = matches.next().ok_or_else(|| {
                    invalid(format!(
                        "sql: unknown aggregate output '{name}' in ORDER BY"
                    ))
                })?;
                if matches.next().is_some() {
                    return Err(invalid(format!(
                        "sql: ambiguous aggregate output '{name}' in ORDER BY"
                    )));
                }
                Ok((index, *ascending))
            })
            .transpose()?;
        let mut groups = BTreeMap::new();
        if key_indexes.is_empty() {
            groups.insert(Vec::new(), initial_cells(&fields));
        }
        Ok(Self {
            key_indexes,
            fields,
            columns,
            order,
            limit: select.limit,
            offset: select.offset,
            groups,
        })
    }

    pub(super) fn push(&mut self, row: &[Value]) -> io::Result<()> {
        let key = self
            .key_indexes
            .iter()
            .map(|&index| row[index].clone())
            .collect();
        let cells = self
            .groups
            .entry(key)
            .or_insert_with(|| initial_cells(&self.fields));
        for (field, cell) in self.fields.iter().zip(cells) {
            let Field::Measure(kind, index) = *field else {
                continue;
            };
            let value = index.map(|index| &row[index]);
            if value == Some(&Value::Null) {
                continue;
            }
            match (kind, cell, value) {
                (Aggregate::Count, Cell::Value(Value::Integer(count)), _) => {
                    *count = count
                        .checked_add(1)
                        .ok_or_else(|| invalid("sql: COUNT overflow"))?;
                }
                (Aggregate::Sum, Cell::Sum(sum), Some(Value::Integer(value))) => {
                    // Check the final sum so cancellation works in any scan order.
                    *sum = Some(sum.unwrap_or(0) + i128::from(*value));
                }
                (Aggregate::Min | Aggregate::Max, Cell::Value(best), Some(value)) => {
                    if *best == Value::Null
                        || (kind == Aggregate::Min && value < best)
                        || (kind == Aggregate::Max && value > best)
                    {
                        best.clone_from(value);
                    }
                }
                _ => return Err(invalid("sql: invalid aggregate input")),
            }
        }
        Ok(())
    }

    /// CountScan supplies the one global group's result for every COUNT(*)
    /// alias. Keep ordinary aggregate projection, OFFSET and LIMIT semantics.
    pub(super) fn finish_count(mut self, count: i64) -> io::Result<SqlResult> {
        debug_assert!(self.key_indexes.is_empty());
        debug_assert!(self
            .fields
            .iter()
            .all(|field| matches!(field, Field::Measure(Aggregate::Count, None))));
        for cells in self.groups.values_mut() {
            cells.fill_with(|| Cell::Value(Value::Integer(count)));
        }
        self.finish()
    }

    pub(super) fn finish(self) -> io::Result<SqlResult> {
        let mut rows = Vec::new();
        for (key, cells) in self.groups {
            let mut row = Vec::with_capacity(self.fields.len());
            for (field, cell) in self.fields.iter().zip(cells) {
                row.push(match (field, cell) {
                    (Field::Key(position), _) => key[*position].clone(),
                    (_, Cell::Value(value)) => value,
                    (_, Cell::Sum(None)) => Value::Null,
                    (_, Cell::Sum(Some(sum))) => {
                        Value::Integer(i64::try_from(sum).map_err(|_| {
                            invalid("sql: SUM exceeds the signed 64-bit result range")
                        })?)
                    }
                });
            }
            rows.push(row);
        }
        if let Some((index, ascending)) = self.order {
            rows.sort_by(|left, right| {
                let order = left[index].cmp(&right[index]);
                if ascending {
                    order
                } else {
                    order.reverse()
                }
            });
        }
        rows.drain(..self.offset.min(rows.len()));
        if let Some(limit) = self.limit {
            rows.truncate(limit);
        }
        Ok(SqlResult::Rows {
            columns: self.columns,
            rows,
        })
    }
}

fn initial_cells(fields: &[Field]) -> Vec<Cell> {
    fields
        .iter()
        .map(|field| match field {
            Field::Measure(Aggregate::Count, _) => Cell::Value(Value::Integer(0)),
            Field::Measure(Aggregate::Sum, _) => Cell::Sum(None),
            _ => Cell::Value(Value::Null),
        })
        .collect()
}

fn source_index(schema: &Schema, name: &str) -> io::Result<usize> {
    schema
        .column_index(name)
        .ok_or_else(|| invalid(format!("sql: unknown column '{name}'")))
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}
