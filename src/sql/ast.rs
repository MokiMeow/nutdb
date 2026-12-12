use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DataType {
    Integer,
    Text,
    Boolean,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub enum Value {
    Null,
    Integer(i64),
    Text(String),
    Boolean(bool),
}

impl fmt::Display for Value {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => write!(formatter, "NULL"),
            Self::Integer(value) => write!(formatter, "{value}"),
            Self::Text(value) => write!(formatter, "{value}"),
            Self::Boolean(value) => write!(formatter, "{value}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnDef {
    pub name: String,
    pub data_type: DataType,
    pub primary_key: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinaryOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Expr {
    Column(String),
    Literal(Value),
    Not(Box<Expr>),
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Projection {
    All,
    Columns(Vec<String>),
    Aggregates(Vec<SelectItem>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Aggregate {
    Count,
    Sum,
    Min,
    Max,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SelectItem {
    Column(String),
    Aggregate {
        kind: Aggregate,
        column: Option<String>,
        alias: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Select {
    pub table: String,
    pub join: Option<Join>,
    pub projection: Projection,
    pub filter: Option<Expr>,
    pub group_by: Vec<String>,
    pub order_by: Option<(String, bool)>,
    pub limit: Option<usize>,
    pub offset: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Join {
    pub kind: JoinKind,
    pub table: String,
    pub left_alias: Option<String>,
    pub right_alias: Option<String>,
    pub operands: (String, String),
}

impl Select {
    pub fn is_grouped(&self) -> bool {
        !self.group_by.is_empty() || matches!(self.projection, Projection::Aggregates(_))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictClause {
    pub target: Option<String>,
    pub action: ConflictAction,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConflictAction {
    Nothing,
    Update(Vec<(String, ConflictValue)>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConflictValue {
    Literal(Value),
    Excluded(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Statement {
    CreateTable {
        table: String,
        columns: Vec<ColumnDef>,
    },
    Insert {
        table: String,
        columns: Vec<String>,
        values: Vec<Value>,
    },
    Upsert {
        table: String,
        columns: Vec<String>,
        values: Vec<Value>,
        conflict: ConflictClause,
    },
    Select(Select),
    Update {
        table: String,
        assignments: Vec<(String, Value)>,
        filter: Option<Expr>,
    },
    Delete {
        table: String,
        filter: Option<Expr>,
    },
    Returning {
        mutation: Box<Statement>,
        projection: Projection,
    },
    Begin,
    Commit,
    Rollback,
    Savepoint(String),
    RollbackTo(String),
    Release(String),
    Explain(Select),
    ExplainMutation(Box<Statement>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SqlResult {
    Affected(usize),
    Rows {
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
    },
    Begun,
    Committed,
    RolledBack,
    Saved(String),
    RolledBackTo(String),
    Released(String),
    Explain(String),
}
