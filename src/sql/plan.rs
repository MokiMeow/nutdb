//! Rule-based physical planning.

use std::fmt;

use crate::catalog::Schema;

use super::ast::{Aggregate, BinaryOp, Expr, Projection, Select, SelectItem, Value};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Access {
    FullScan,
    PrimaryKey(Value),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub access: Access,
    pub select: Select,
}

pub fn plan_select(select: &Select, schema: &Schema) -> Plan {
    Plan {
        access: plan_access(select.filter.as_ref(), schema),
        select: select.clone(),
    }
}

pub(super) fn plan_access(filter: Option<&Expr>, schema: &Schema) -> Access {
    let primary = &schema.columns[schema.primary_index()].name;
    filter
        .and_then(|expr| primary_equality(expr, primary))
        .map(Access::PrimaryKey)
        .unwrap_or(Access::FullScan)
}

fn primary_equality(expr: &Expr, primary: &str) -> Option<Value> {
    let Expr::Binary {
        op: BinaryOp::Eq,
        left,
        right,
    } = expr
    else {
        return None;
    };
    match (&**left, &**right) {
        (Expr::Column(column), Expr::Literal(value)) if column == primary => Some(value.clone()),
        (Expr::Literal(value), Expr::Column(column)) if column == primary => Some(value.clone()),
        _ => None,
    }
}

pub(super) fn window_size(limit: usize, offset: usize) -> usize {
    if limit == 0 {
        0
    } else {
        limit.saturating_add(offset)
    }
}

impl Plan {
    // Without a predicate, join or aggregate, a visible key identifies a
    // result row even when the projected columns omit the ordering column.
    pub(super) fn rank_at_scan(&self) -> Option<(&str, bool, usize)> {
        let (column, ascending) = self.select.order_by.as_ref()?;
        let limit = self.select.limit?;
        // Point reads are cheap for a page but can dominate a bulk export.
        // Bound the extra lookups independently of the offset: skipped keys
        // take heap space but never trigger a second read.
        const MAX_DEFERRED_FETCHES: usize = 256;
        if limit > MAX_DEFERRED_FETCHES
            || self.select.filter.is_some()
            || self.select.join.is_some()
            || self.select.is_grouped()
        {
            return None;
        }
        Some((column, *ascending, window_size(limit, self.select.offset)))
    }

    // Only COUNT(*) depends exclusively on row visibility. COUNT(column)
    // must inspect NULLs, and a filter may still fail on an individual row.
    pub(super) fn counts_at_scan(&self) -> bool {
        let Projection::Aggregates(items) = &self.select.projection else {
            return false;
        };
        matches!(self.access, Access::FullScan)
            && self.select.join.is_none()
            && self.select.filter.is_none()
            && self.select.group_by.is_empty()
            && !items.is_empty()
            && items.iter().all(|item| {
                matches!(
                    item,
                    SelectItem::Aggregate {
                        kind: Aggregate::Count,
                        column: None,
                        ..
                    }
                )
            })
    }

    // Predicates must still evaluate every candidate to report errors. Joins,
    // grouping and ordering also break the visible-key to result-row mapping.
    pub(super) fn pages_at_scan(&self) -> bool {
        matches!(self.access, Access::FullScan)
            && self.select.join.is_none()
            && self.select.filter.is_none()
            && self.select.order_by.is_none()
            && !self.select.is_grouped()
            && (self.select.limit.is_some() || self.select.offset != 0)
    }
}

impl fmt::Display for Plan {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some((column, ascending, limit)) = self.rank_at_scan() {
            let direction = if ascending { "ASC" } else { "DESC" };
            write!(
                formatter,
                "RankScan(table={}, order={column} {direction}, limit={limit})",
                self.select.table
            )?;
            if self.select.offset != 0 {
                write!(formatter, " -> Offset({})", self.select.offset)?;
            }
            return write!(formatter, " -> Fetch -> Project");
        }
        if self.counts_at_scan() {
            write!(formatter, "CountScan(table={})", self.select.table)?;
            return format_window(&self.select, formatter);
        }
        if self.pages_at_scan() {
            write!(
                formatter,
                "PageScan(table={}, offset={}",
                self.select.table, self.select.offset
            )?;
            if let Some(limit) = self.select.limit {
                write!(formatter, ", limit={limit}")?;
            }
            return write!(formatter, ") -> Project");
        }
        write!(formatter, "{}", self.access.describe(&self.select.table))?;
        format_select_tail(&self.select, formatter)
    }
}

impl Access {
    pub(super) fn describe(&self, table: &str) -> String {
        match self {
            Self::FullScan => format!("Scan(table={table})"),
            Self::PrimaryKey(value) => format!("IndexLookup(table={table}, primary_key={value})"),
        }
    }
}

pub(super) fn format_select_tail(
    select: &Select,
    formatter: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    if select.filter.is_some() {
        write!(formatter, " -> Filter")?;
    }
    if select.is_grouped() {
        write!(
            formatter,
            " -> Aggregate(group_by={})",
            select.group_by.join(",")
        )?;
    } else if let (Some((column, ascending)), Some(limit)) = (&select.order_by, select.limit) {
        let direction = if *ascending { "ASC" } else { "DESC" };
        let limit = window_size(limit, select.offset);
        write!(
            formatter,
            " -> TopN({column} {direction}, limit={limit}) -> Project"
        )?;
        if select.offset > 0 {
            write!(formatter, " -> Offset({})", select.offset)?;
        }
        return Ok(());
    }
    write!(formatter, " -> Project")?;
    if let Some((column, ascending)) = &select.order_by {
        let direction = if *ascending { "ASC" } else { "DESC" };
        write!(formatter, " -> Sort({column} {direction})")?;
    }
    format_window(select, formatter)
}

fn format_window(select: &Select, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    if select.offset > 0 {
        write!(formatter, " -> Offset({})", select.offset)?;
    }
    if let Some(limit) = select.limit {
        write!(formatter, " -> Limit({limit})")?;
    }
    Ok(())
}
