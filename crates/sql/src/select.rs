//! The page and count statements for browsing a table.

use crate::dialect::Paging;
use crate::filter::{Condition, Sort, SortDir, where_sql};
use crate::{Dialect, SqlError};
use dbee_core::{ColumnInfo, RelKind, TableInfo, TableRef};

/// Rows per page. The page statement asks for one more to learn whether a next page exists.
pub const PAGE_SIZE: u64 = 100;

fn where_clause(d: Dialect, table: &TableInfo, cond: &Condition) -> Result<String, SqlError> {
    Ok(where_sql(d, cond, table)?.map(|w| format!(" WHERE {w}")).unwrap_or_default())
}

/// `SELECT <columns> FROM <table> [WHERE ..] [ORDER BY ..] LIMIT 101 OFFSET <page * 100>`, the
/// columns being the table's [`page_columns`](TableInfo::page_columns). The sort is by a visible
/// column.
pub fn page_sql(d: Dialect, table: &TableInfo, cond: &Condition, sort: Option<&Sort>, page: u64) -> Result<String, SqlError> {
    let offset = page.saturating_mul(PAGE_SIZE);
    let paging = match d.rules().paging {
        Paging::LimitOffset => format!(" LIMIT {} OFFSET {offset}", PAGE_SIZE + 1),
    };
    let filter = where_clause(d, table, cond)?;
    Ok(format!("{}{paging}", select_sql(d, table, &table.page_columns(), &filter, sort)?))
}

/// Every row a table tab pages through, in the order its pages show them: [`page_sql`] without
/// the paging, and with only the visible columns (a hidden row key, which a page keeps for its
/// edits, is not part of what the tab shows). An export of the tab (`table.export`) runs this.
pub fn rows_sql(d: Dialect, table: &TableInfo, cond: &Condition, sort: Option<&Sort>) -> Result<String, SqlError> {
    let visible: Vec<&ColumnInfo> = table.visible_columns().collect();
    select_sql(d, table, &visible, &where_clause(d, table, cond)?, sort)
}

/// Every row of `table` for an export that writes each of `others` into a file of its own:
/// [`rows_sql`], except that a PostgreSQL table, whose rows include its inheritance descendants',
/// leaves to its file the rows of a descendant in `others` and of that descendant's own
/// descendants, so no row is written twice. A descendant not in `others` stays in its file. A
/// partitioned table's partitions are never in `others` (the catalog does not list them).
pub fn rows_beside_sql(d: Dialect, table: &TableInfo, others: &[TableRef]) -> Result<String, SqlError> {
    let visible: Vec<&ColumnInfo> = table.visible_columns().collect();
    if d != Dialect::Postgres || table.kind != RelKind::Table || others.is_empty() {
        return select_sql(d, table, &visible, "", None);
    }
    let regclass = |t: &TableRef| -> Result<String, SqlError> { Ok(format!("{}::regclass", d.literal(&d.table(t)?)?)) };
    let others = others.iter().map(regclass).collect::<Result<Vec<_>, _>>()?.join(", ");
    let select = select_sql(d, table, &visible, " WHERE tableoid IN (SELECT oid FROM kept)", None)?;
    Ok(format!(
        "WITH RECURSIVE kept(oid) AS (SELECT {}::oid UNION SELECT i.inhrelid FROM pg_catalog.pg_inherits i \
         JOIN kept k ON i.inhparent = k.oid WHERE i.inhrelid NOT IN ({others})) {select}",
        regclass(&table.table)?
    ))
}

/// `SELECT <columns> FROM <table><filter> [ORDER BY <sort>, <row key>]`: the sort column first,
/// then the row key's columns, so rows that tie on the sort keep one order from page to page.
fn select_sql(d: Dialect, table: &TableInfo, columns: &[&ColumnInfo], filter: &str, sort: Option<&Sort>) -> Result<String, SqlError> {
    let columns = columns.iter().map(|c| d.ident(&c.name)).collect::<Result<Vec<_>, _>>()?.join(", ");
    let mut order = Vec::new();
    let mut sorted_by = None;
    if let Some(sort) = sort {
        let column = table.visible_column(&sort.column).ok_or_else(|| SqlError::UnknownColumn(sort.column.clone()))?;
        let dir = match sort.dir {
            SortDir::Asc => "ASC",
            SortDir::Desc => "DESC",
        };
        order.push(format!("{} {dir}", d.ident(&column.name)?));
        sorted_by = Some(column.name.as_str());
    }
    for key in table.row_key().unwrap_or_default() {
        if Some(key.name.as_str()) != sorted_by {
            order.push(d.ident(&key.name)?);
        }
    }
    let order = if order.is_empty() { String::new() } else { format!(" ORDER BY {}", order.join(", ")) };
    Ok(format!("SELECT {columns} FROM {}{filter}{order}", d.table(&table.table)?))
}

/// `SELECT count(*) FROM <table> [WHERE ..]`, `count(*)` as the engine's rules write it.
pub fn count_sql(d: Dialect, table: &TableInfo, cond: &Condition) -> Result<String, SqlError> {
    Ok(format!("SELECT {} FROM {}{}", d.rules().count_all, d.table(&table.table)?, where_clause(d, table, cond)?))
}
