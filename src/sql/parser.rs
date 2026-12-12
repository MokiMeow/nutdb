//! Recursive-descent SQL parser.

use std::io;

use super::ast::{
    Aggregate, BinaryOp, ColumnDef, ConflictAction, ConflictClause, ConflictValue, DataType, Expr,
    Join, JoinKind, Projection, Select, SelectItem, Statement, Value,
};
use super::lexer::{error, lex, Token, TokenKind};

pub fn parse(source: &str) -> io::Result<Vec<Statement>> {
    let mut parser = Parser {
        tokens: lex(source)?,
        offset: 0,
    };
    let mut statements = Vec::new();
    while !parser.at_end() {
        if parser.consume_simple(&TokenKind::Semicolon) {
            continue;
        }
        statements.push(parser.statement()?);
        if !parser.consume_simple(&TokenKind::Semicolon) && !parser.at_end() {
            return Err(parser.expected("';' between statements"));
        }
    }
    if statements.is_empty() {
        return Err(error(0, "expected a statement"));
    }
    Ok(statements)
}

struct Parser {
    tokens: Vec<Token>,
    offset: usize,
}

impl Parser {
    fn statement(&mut self) -> io::Result<Statement> {
        if self.consume_word("CREATE") {
            self.expect_word("TABLE")?;
            return self.create_table();
        }
        if self.consume_word("INSERT") {
            self.expect_word("INTO")?;
            let statement = self.insert()?;
            return self.returning(statement);
        }
        if let Some(statement) = self.query_statement()? {
            return Ok(statement);
        }
        if self.consume_word("BEGIN") {
            return Ok(Statement::Begin);
        }
        if self.consume_word("COMMIT") {
            return Ok(Statement::Commit);
        }
        if self.consume_word("ROLLBACK") {
            if self.consume_word("TO") {
                self.consume_word("SAVEPOINT");
                return Ok(Statement::RollbackTo(self.identifier()?));
            }
            return Ok(Statement::Rollback);
        }
        if self.consume_word("SAVEPOINT") {
            return Ok(Statement::Savepoint(self.identifier()?));
        }
        if self.consume_word("RELEASE") {
            self.consume_word("SAVEPOINT");
            return Ok(Statement::Release(self.identifier()?));
        }
        if self.consume_word("EXPLAIN") {
            let statement = self
                .query_statement()?
                .ok_or_else(|| self.expected("SELECT, UPDATE, or DELETE"))?;
            return Ok(match statement {
                Statement::Select(select) => Statement::Explain(select),
                mutation => Statement::ExplainMutation(Box::new(mutation)),
            });
        }
        Err(self.expected("CREATE, INSERT, SELECT, UPDATE, DELETE, or transaction command"))
    }

    fn query_statement(&mut self) -> io::Result<Option<Statement>> {
        if self.consume_word("SELECT") {
            return self.select_after_keyword().map(Statement::Select).map(Some);
        }
        if self.consume_word("UPDATE") {
            let statement = self.update()?;
            return self.returning(statement).map(Some);
        }
        if self.consume_word("DELETE") {
            self.expect_word("FROM")?;
            let statement = self.delete()?;
            return self.returning(statement).map(Some);
        }
        Ok(None)
    }

    fn returning(&mut self, mutation: Statement) -> io::Result<Statement> {
        if !self.consume_word("RETURNING") {
            return Ok(mutation);
        }
        let projection = if self.consume_simple(&TokenKind::Star) {
            Projection::All
        } else {
            let mut columns = vec![self.identifier()?];
            while self.consume_simple(&TokenKind::Comma) {
                columns.push(self.identifier()?);
            }
            Projection::Columns(columns)
        };
        Ok(Statement::Returning {
            mutation: Box::new(mutation),
            projection,
        })
    }

    fn create_table(&mut self) -> io::Result<Statement> {
        let table = self.identifier()?;
        self.expect_simple(TokenKind::LeftParen, "'('")?;
        let mut columns = Vec::new();
        loop {
            let name = self.identifier()?;
            let type_name = self.word()?;
            let data_type = match type_name.as_str() {
                "INT" | "INTEGER" => DataType::Integer,
                "TEXT" => DataType::Text,
                "BOOL" | "BOOLEAN" => DataType::Boolean,
                _ => return Err(self.expected("INT, TEXT, or BOOLEAN")),
            };
            let primary_key = if self.consume_word("PRIMARY") {
                self.expect_word("KEY")?;
                true
            } else {
                false
            };
            columns.push(ColumnDef {
                name,
                data_type,
                primary_key,
            });
            if !self.consume_simple(&TokenKind::Comma) {
                break;
            }
        }
        self.expect_simple(TokenKind::RightParen, "')'")?;
        Ok(Statement::CreateTable { table, columns })
    }

    fn insert(&mut self) -> io::Result<Statement> {
        let table = self.identifier()?;
        self.expect_simple(TokenKind::LeftParen, "'('")?;
        let columns = self.identifier_list(TokenKind::RightParen)?;
        self.expect_word("VALUES")?;
        self.expect_simple(TokenKind::LeftParen, "'('")?;
        let mut values = Vec::new();
        loop {
            values.push(self.literal()?);
            if !self.consume_simple(&TokenKind::Comma) {
                break;
            }
        }
        self.expect_simple(TokenKind::RightParen, "')'")?;
        if self.consume_word("ON") {
            return Ok(Statement::Upsert {
                table,
                columns,
                values,
                conflict: self.conflict_clause()?,
            });
        }
        Ok(Statement::Insert {
            table,
            columns,
            values,
        })
    }

    fn conflict_clause(&mut self) -> io::Result<ConflictClause> {
        self.expect_word("CONFLICT")?;
        let target = if self.consume_simple(&TokenKind::LeftParen) {
            let column = self.identifier()?;
            self.expect_simple(TokenKind::RightParen, "')'")?;
            Some(column)
        } else {
            None
        };
        self.expect_word("DO")?;
        let action = if self.consume_word("NOTHING") {
            ConflictAction::Nothing
        } else {
            self.expect_word("UPDATE")?;
            if target.is_none() {
                return Err(self.expected("primary-key target for DO UPDATE"));
            }
            self.expect_word("SET")?;
            ConflictAction::Update(self.assignments(Self::conflict_value)?)
        };
        Ok(ConflictClause { target, action })
    }

    fn conflict_value(&mut self) -> io::Result<ConflictValue> {
        if self.consume_word("EXCLUDED") {
            self.expect_simple(TokenKind::Dot, "'.' after EXCLUDED")?;
            return self.identifier().map(ConflictValue::Excluded);
        }
        self.literal().map(ConflictValue::Literal)
    }

    fn select_after_keyword(&mut self) -> io::Result<Select> {
        let projection = if self.consume_simple(&TokenKind::Star) {
            Projection::All
        } else {
            self.select_items()?
        };
        self.expect_word("FROM")?;
        let table = self.identifier()?;
        let left_alias = self.table_alias()?;
        let join = self.join_after_table(left_alias)?;
        let filter = if self.consume_word("WHERE") {
            Some(self.expr()?)
        } else {
            None
        };
        let mut group_by = Vec::new();
        if self.consume_word("GROUP") {
            self.expect_word("BY")?;
            loop {
                group_by.push(self.column_ref()?);
                if !self.consume_simple(&TokenKind::Comma) {
                    break;
                }
            }
        }
        let order_by = if self.consume_word("ORDER") {
            self.expect_word("BY")?;
            let column = self.column_ref()?;
            let ascending = if self.consume_word("DESC") {
                false
            } else {
                self.consume_word("ASC");
                true
            };
            Some((column, ascending))
        } else {
            None
        };
        let limit = self.row_count("LIMIT")?;
        let offset = self.row_count("OFFSET")?.unwrap_or(0);
        Ok(Select {
            table,
            join,
            projection,
            filter,
            group_by,
            order_by,
            limit,
            offset,
        })
    }

    fn row_count(&mut self, clause: &str) -> io::Result<Option<usize>> {
        if !self.consume_word(clause) {
            return Ok(None);
        }
        let token = self.advance();
        if let TokenKind::Integer(value) = token.kind {
            if let Ok(count) = usize::try_from(value) {
                return Ok(Some(count));
            }
        }
        Err(error(
            token.pos,
            &format!("{clause} expects a nonnegative integer"),
        ))
    }

    fn table_alias(&mut self) -> io::Result<Option<String>> {
        if self.consume_word("AS") {
            Ok(Some(self.identifier()?))
        } else {
            Ok(None)
        }
    }

    fn join_after_table(&mut self, left_alias: Option<String>) -> io::Result<Option<Join>> {
        let kind = if self.consume_word("LEFT") {
            self.consume_word("OUTER");
            self.expect_word("JOIN")?;
            JoinKind::Left
        } else if self.consume_word("INNER") {
            self.expect_word("JOIN")?;
            JoinKind::Inner
        } else if self.consume_word("JOIN") {
            JoinKind::Inner
        } else {
            if left_alias.is_some() {
                return Err(self.expected("JOIN after table alias"));
            }
            return Ok(None);
        };
        let table = self.identifier()?;
        let right_alias = self.table_alias()?;
        self.expect_word("ON")?;
        let first = self.column_ref()?;
        self.expect_simple(TokenKind::Eq, "'=' in JOIN condition")?;
        let second = self.column_ref()?;
        Ok(Some(Join {
            kind,
            table,
            left_alias,
            right_alias,
            operands: (first, second),
        }))
    }

    fn update(&mut self) -> io::Result<Statement> {
        let table = self.identifier()?;
        self.expect_word("SET")?;
        let assignments = self.assignments(Self::literal)?;
        let filter = if self.consume_word("WHERE") {
            Some(self.expr()?)
        } else {
            None
        };
        Ok(Statement::Update {
            table,
            assignments,
            filter,
        })
    }

    fn assignments<T>(
        &mut self,
        value: fn(&mut Self) -> io::Result<T>,
    ) -> io::Result<Vec<(String, T)>> {
        let mut assignments = Vec::new();
        loop {
            let column = self.identifier()?;
            self.expect_simple(TokenKind::Eq, "'='")?;
            assignments.push((column, value(self)?));
            if !self.consume_simple(&TokenKind::Comma) {
                return Ok(assignments);
            }
        }
    }

    fn delete(&mut self) -> io::Result<Statement> {
        let table = self.identifier()?;
        let filter = if self.consume_word("WHERE") {
            Some(self.expr()?)
        } else {
            None
        };
        Ok(Statement::Delete { table, filter })
    }

    fn expr(&mut self) -> io::Result<Expr> {
        self.or()
    }

    fn or(&mut self) -> io::Result<Expr> {
        let mut expr = self.and()?;
        while self.consume_word("OR") {
            expr = Expr::Binary {
                op: BinaryOp::Or,
                left: Box::new(expr),
                right: Box::new(self.and()?),
            };
        }
        Ok(expr)
    }

    fn and(&mut self) -> io::Result<Expr> {
        let mut expr = self.negation()?;
        while self.consume_word("AND") {
            expr = Expr::Binary {
                op: BinaryOp::And,
                left: Box::new(expr),
                right: Box::new(self.negation()?),
            };
        }
        Ok(expr)
    }

    fn negation(&mut self) -> io::Result<Expr> {
        // The lexer also permits a legacy column named NOT. Operators or
        // clause boundaries following it leave it in column position.
        let has_operand = match self.tokens.get(self.offset + 1).map(|token| &token.kind) {
            Some(TokenKind::Word(word)) => !matches!(
                word.as_str(),
                "AND" | "OR" | "IS" | "ORDER" | "GROUP" | "LIMIT" | "OFFSET"
            ),
            Some(TokenKind::LeftParen | TokenKind::Integer(_) | TokenKind::String(_)) => true,
            _ => false,
        };
        if has_operand && self.consume_word("NOT") {
            return Ok(Expr::Not(Box::new(self.negation()?)));
        }
        self.comparison()
    }

    fn comparison(&mut self) -> io::Result<Expr> {
        let left = self.primary()?;
        let op = match self.peek().kind {
            TokenKind::Eq => Some(BinaryOp::Eq),
            TokenKind::Ne => Some(BinaryOp::Ne),
            TokenKind::Lt => Some(BinaryOp::Lt),
            TokenKind::Le => Some(BinaryOp::Le),
            TokenKind::Gt => Some(BinaryOp::Gt),
            TokenKind::Ge => Some(BinaryOp::Ge),
            _ => None,
        };
        let expr = if let Some(op) = op {
            self.offset += 1;
            Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(self.primary()?),
            }
        } else {
            left
        };
        if self.consume_word("IS") {
            let negated = self.consume_word("NOT");
            self.expect_word("NULL")?;
            return Ok(Expr::IsNull {
                expr: Box::new(expr),
                negated,
            });
        }
        Ok(expr)
    }

    fn primary(&mut self) -> io::Result<Expr> {
        if self.consume_simple(&TokenKind::LeftParen) {
            let expr = self.expr()?;
            self.expect_simple(TokenKind::RightParen, "')'")?;
            return Ok(expr);
        }
        match self.peek().kind.clone() {
            TokenKind::Integer(_) | TokenKind::String(_) => Ok(Expr::Literal(self.literal()?)),
            TokenKind::Word(ref word) if matches!(word.as_str(), "NULL" | "TRUE" | "FALSE") => {
                Ok(Expr::Literal(self.literal()?))
            }
            TokenKind::Word(_) => Ok(Expr::Column(self.column_ref()?)),
            _ => Err(self.expected("column, literal, or parenthesized expression")),
        }
    }

    fn literal(&mut self) -> io::Result<Value> {
        let token = self.advance().clone();
        match token.kind {
            TokenKind::Integer(value) => Ok(Value::Integer(value)),
            TokenKind::String(value) => Ok(Value::Text(value)),
            TokenKind::Word(word) if word == "NULL" => Ok(Value::Null),
            TokenKind::Word(word) if word == "TRUE" => Ok(Value::Boolean(true)),
            TokenKind::Word(word) if word == "FALSE" => Ok(Value::Boolean(false)),
            _ => Err(error(token.pos, "expected a literal value")),
        }
    }

    fn identifier_list(&mut self, end: TokenKind) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        loop {
            names.push(self.identifier()?);
            if self.consume_simple(&end) {
                break;
            }
            self.expect_simple(TokenKind::Comma, "','")?;
        }
        Ok(names)
    }

    fn select_items(&mut self) -> io::Result<Projection> {
        let mut items = Vec::new();
        loop {
            let pos = self.peek().pos;
            let name = self.column_ref()?;
            let item = if self.consume_simple(&TokenKind::LeftParen) {
                let kind = match name.as_str() {
                    "COUNT" => Aggregate::Count,
                    "SUM" => Aggregate::Sum,
                    "MIN" => Aggregate::Min,
                    "MAX" => Aggregate::Max,
                    _ => return Err(error(pos, "unknown aggregate function")),
                };
                let column = if kind == Aggregate::Count && self.consume_simple(&TokenKind::Star) {
                    None
                } else {
                    Some(self.column_ref()?)
                };
                self.expect_simple(TokenKind::RightParen, "')'")?;
                let alias = if self.consume_word("AS") {
                    Some(self.identifier()?)
                } else {
                    None
                };
                SelectItem::Aggregate {
                    kind,
                    column,
                    alias,
                }
            } else {
                SelectItem::Column(name)
            };
            items.push(item);
            if self.check_word("FROM") {
                break;
            }
            self.expect_simple(TokenKind::Comma, "','")?;
        }
        if items
            .iter()
            .all(|item| matches!(item, SelectItem::Column(_)))
        {
            let names = items.into_iter().filter_map(|item| match item {
                SelectItem::Column(name) => Some(name),
                _ => None,
            });
            Ok(Projection::Columns(names.collect()))
        } else {
            Ok(Projection::Aggregates(items))
        }
    }

    fn identifier(&mut self) -> io::Result<String> {
        self.word()
    }

    fn column_ref(&mut self) -> io::Result<String> {
        let name = self.identifier()?;
        if self.consume_simple(&TokenKind::Dot) {
            Ok(format!("{name}.{}", self.identifier()?))
        } else {
            Ok(name)
        }
    }

    fn word(&mut self) -> io::Result<String> {
        let token = self.advance().clone();
        match token.kind {
            TokenKind::Word(word) => Ok(word),
            _ => Err(error(token.pos, "expected an identifier")),
        }
    }

    fn expect_word(&mut self, word: &str) -> io::Result<()> {
        if self.consume_word(word) {
            Ok(())
        } else {
            Err(self.expected(&format!("'{word}'")))
        }
    }

    fn consume_word(&mut self, word: &str) -> bool {
        if self.check_word(word) {
            self.offset += 1;
            true
        } else {
            false
        }
    }

    fn check_word(&self, word: &str) -> bool {
        matches!(&self.peek().kind, TokenKind::Word(candidate) if candidate == word)
    }

    fn expect_simple(&mut self, kind: TokenKind, description: &str) -> io::Result<()> {
        if self.consume_simple(&kind) {
            Ok(())
        } else {
            Err(self.expected(description))
        }
    }

    fn consume_simple(&mut self, kind: &TokenKind) -> bool {
        if &self.peek().kind == kind {
            self.offset += 1;
            true
        } else {
            false
        }
    }

    fn expected(&self, expected: &str) -> io::Error {
        error(self.peek().pos, &format!("expected {expected}"))
    }

    fn advance(&mut self) -> &Token {
        let index = self.offset;
        if !self.at_end() {
            self.offset += 1;
        }
        &self.tokens[index]
    }

    fn peek(&self) -> &Token {
        &self.tokens[self.offset]
    }

    fn at_end(&self) -> bool {
        self.peek().kind == TokenKind::End
    }
}
