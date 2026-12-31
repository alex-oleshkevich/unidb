use crate::db::{Cell, DbError, End, Engine, Event, Session};
use crate::split::{Scan, Token};

const MAX_ROWS: usize = 200_000;
// The query for PostgreSQL has the same limit: a longer list would not fit into one cell
const MAX_VALUES: usize = 400;
const MAX_TYPE_CHARS: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectKind {
    Table,
    View,
}

// Who writes the values of a column
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Fill {
    #[default]
    Anyone,
    // An insert may not name it
    Computed,
    // An insert may name it only when it insists
    Identity,
    // MySQL counts it on when it gets a 0
    Counter,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableColumn {
    pub name: String,
    pub type_name: String,
    pub nullable: bool,
    // Its place in the primary key, from 1
    pub key_place: Option<u32>,
    // MySQL leaves it out of *
    pub is_invisible: bool,
    pub fill: Fill,
    // PostgreSQL refuses to sort by json, xml, point and some other types
    pub has_order: bool,
    // What an enum allows, empty for any other type
    pub values: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Table {
    pub schema: String,
    pub name: String,
    pub kind: ObjectKind,
    pub estimated_rows: Option<u64>,
    // Only SQLite has it, and not in every table
    pub has_rowid: bool,
    // Columns of a virtual table that a condition can name and * leaves out
    pub has_hidden_columns: bool,
    pub columns: Vec<TableColumn>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForeignKey {
    // Several columns can make one link
    pub constraint: String,
    pub schema: String,
    pub table: String,
    pub column: String,
    pub target_schema: String,
    pub target_table: String,
    pub target_column: String,
    // Only SQLite lets the two columns have different ones
    pub has_collation: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Named {
    pub schema: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Catalog {
    pub current_schema: String,
    pub tables: Vec<Table>,
    pub foreign_keys: Vec<ForeignKey>,
    pub functions: Vec<Named>,
    pub types: Vec<Named>,
}

impl Table {
    pub fn key(&self) -> Vec<&str> {
        let mut key: Vec<_> = self
            .columns
            .iter()
            .filter_map(|column| Some((column.key_place?, column.name.as_str())))
            .collect();
        key.sort_unstable();

        key.into_iter().map(|(_, name)| name).collect()
    }
}

impl Catalog {
    // The current one comes first
    pub fn schemas(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .tables
            .iter()
            .map(|table| &table.schema)
            .chain(self.functions.iter().map(|named| &named.schema))
            .chain(self.types.iter().map(|named| &named.schema))
            .chain([&self.current_schema])
            .filter(|name| !name.is_empty())
            .cloned()
            .collect();
        names.sort_by_key(|name| (*name != self.current_schema, name.clone()));
        names.dedup();

        names
    }

    pub fn table(&self, engine: Engine, schema: &str, name: &str) -> Option<&Table> {
        let mut tables = self.tables.iter().filter(|table| table.schema == schema);
        match engine {
            Engine::Sqlite => tables.find(|table| table.name.eq_ignore_ascii_case(name)),
            Engine::Postgres | Engine::MySql => tables.find(|table| table.name == name),
        }
    }

    pub async fn load(session: &Session, engine: Engine) -> Result<Self, DbError> {
        let queries = queries(engine);

        let current_schema = read::<1>(session, queries.current_schema)
            .await?
            .into_iter()
            .next()
            .map(|[schema]| schema)
            .unwrap_or_default();
        let mut tables: Vec<Table> = Vec::new();
        for [
            schema,
            name,
            kind,
            rows,
            column,
            type_name,
            nullable,
            key_place,
            values,
            has_rowid,
            is_invisible,
            fill,
            has_order,
            has_hidden_columns,
        ] in read(session, queries.columns).await?
        {
            let is_same = tables
                .last()
                .is_some_and(|table| table.schema == schema && table.name == name);
            if !is_same {
                tables.push(Table {
                    schema,
                    name,
                    kind: if kind == "view" {
                        ObjectKind::View
                    } else {
                        ObjectKind::Table
                    },
                    estimated_rows: rows.parse().ok(),
                    has_rowid: has_rowid == "1",
                    has_hidden_columns: has_hidden_columns == "1",
                    columns: Vec::new(),
                });
            }
            if let Some(table) = tables.last_mut().filter(|_| !column.is_empty()) {
                let mut values = match engine {
                    Engine::MySql => listed(&type_name),
                    Engine::Postgres | Engine::Sqlite => {
                        serde_json::from_str(&values).unwrap_or_default()
                    }
                };
                values.truncate(MAX_VALUES);
                table.columns.push(TableColumn {
                    name: column,
                    values,
                    // Every offer of a column carries it, and MySQL lists the values in it
                    type_name: type_name.chars().take(MAX_TYPE_CHARS).collect(),
                    nullable: nullable == "1",
                    key_place: key_place.parse().ok(),
                    is_invisible: is_invisible == "1",
                    fill: match fill.as_str() {
                        "computed" => Fill::Computed,
                        "identity" => Fill::Identity,
                        "counter" => Fill::Counter,
                        _ => Fill::Anyone,
                    },
                    has_order: has_order != "0",
                });
            }
        }

        let foreign_keys = read(session, queries.foreign_keys)
            .await?
            .into_iter()
            .map(
                |[
                    constraint,
                    schema,
                    table,
                    column,
                    target_schema,
                    target_table,
                    target_column,
                    has_collation,
                ]| ForeignKey {
                    constraint,
                    schema,
                    table,
                    column,
                    target_schema,
                    target_table,
                    target_column,
                    has_collation: has_collation == "1",
                },
            )
            .collect();
        let functions = named(session, queries.functions).await?;
        let types = named(session, queries.types).await?;

        Ok(Self {
            current_schema,
            tables,
            foreign_keys,
            functions,
            types,
        })
    }
}

// MySQL keeps the values in the name of the type: enum('new','paid')
fn listed(type_name: &str) -> Vec<String> {
    if !type_name.starts_with("enum(") {
        return Vec::new();
    }

    // Quotes are doubled there and a backslash stands for itself, as in SQLite
    let mut scan = Scan::new(type_name, Engine::Sqlite);
    let mut found = Vec::new();
    while let Some(token) = scan.next() {
        let text = &type_name[scan.start..scan.offset];
        let inner = text
            .strip_prefix('\'')
            .and_then(|text| text.strip_suffix('\''));
        if let (Token::Literal, Some(inner)) = (token, inner) {
            found.push(inner.replace("''", "'"));
        }
    }

    found
}

async fn named(session: &Session, sql: Option<&str>) -> Result<Vec<Named>, DbError> {
    let Some(sql) = sql else {
        return Ok(Vec::new());
    };

    Ok(read(session, sql)
        .await?
        .into_iter()
        .map(|[schema, name]| Named { schema, name })
        .collect())
}

async fn read<const WIDTH: usize>(
    session: &Session,
    sql: &str,
) -> Result<Vec<[String; WIDTH]>, DbError> {
    let mut run = session.run(sql, MAX_ROWS);
    let mut found = Vec::new();
    while let Some(event) = run.next().await {
        match event {
            Event::Rows(rows) => {
                found.extend(rows.into_iter().filter_map(|row| {
                    let texts: Vec<String> = row.into_iter().map(text).collect();
                    <[String; WIDTH]>::try_from(texts).ok()
                }));
            }
            Event::LimitReached => run.cancel(),
            Event::Finished(End::Failed(error)) => return Err(error),
            Event::Columns(_) | Event::Messages(_) | Event::Finished(_) => {}
        }
    }

    Ok(found)
}

fn text(cell: Cell) -> String {
    match cell {
        Cell::Null => String::new(),
        Cell::Number(text) | Cell::Text(text) | Cell::CutText { head: text, .. } => text,
        // information_schema returns some names as binary strings
        Cell::Bytes { head, .. } => String::from_utf8_lossy(&head).into_owned(),
    }
}

struct Queries {
    current_schema: &'static str,
    columns: &'static str,
    foreign_keys: &'static str,
    functions: Option<&'static str>,
    types: Option<&'static str>,
}

fn queries(engine: Engine) -> Queries {
    match engine {
        Engine::Postgres => POSTGRES,
        Engine::MySql => MYSQL,
        Engine::Sqlite => SQLITE,
    }
}

const POSTGRES: Queries = Queries {
    current_schema: "select coalesce(pg_catalog.current_schema(), 'public')",
    // An array and a domain sort when what they are made of does
    columns: "with recursive parts(type_id, part_id) as (
  select distinct a.atttypid, a.atttypid from pg_catalog.pg_attribute a where a.attnum > 0
  union all
  select p.type_id, case t.typtype when 'd' then t.typbasetype else t.typelem end
  from parts p join pg_catalog.pg_type t on t.oid = p.part_id
  where t.typtype = 'd' or t.typcategory = 'A' and t.typelem <> 0
), sortable(type_id) as (
  select p.type_id from parts p join pg_catalog.pg_type t on t.oid = p.part_id
  where t.typtype in ('e', 'r', 'm') or exists (
    select from pg_catalog.pg_opclass o join pg_catalog.pg_am m on m.oid = o.opcmethod
    where m.amname = 'btree' and o.opcdefault and (o.opcintype = t.oid or exists (
      select from pg_catalog.pg_cast s
      where s.castsource = t.oid and s.casttarget = o.opcintype
        and s.castmethod = 'b' and s.castcontext = 'i')))
)
select n.nspname, c.relname,
       case when c.relkind in ('v', 'm') then 'view' else 'table' end,
       case when c.relkind in ('v', 'f') or c.reltuples < 0 then null else c.reltuples::bigint end,
       a.attname, pg_catalog.format_type(a.atttypid, a.atttypmod),
       case when a.attnotnull then 0 else 1 end,
       (select k.place from pg_catalog.pg_constraint p
        cross join lateral pg_catalog.unnest(p.conkey) with ordinality as k(attnum, place)
        where p.conrelid = c.oid and p.contype = 'p' and k.attnum = a.attnum),
       (select pg_catalog.json_agg(v.enumlabel order by v.enumsortorder)::text from (
          select e.enumlabel, e.enumsortorder from pg_catalog.pg_enum e
          where e.enumtypid = a.atttypid order by e.enumsortorder limit 400) v),
       null, null,
       -- PostgreSQL 11 has no attgenerated
       case when a.attidentity = 'a' then 'identity'
            when a.atthasdef and pg_catalog.to_jsonb(a) ->> 'attgenerated' <> '' then 'computed' end,
       case when a.atttypid in (select s.type_id from sortable s) then 1 else 0 end, null
from pg_catalog.pg_class c
join pg_catalog.pg_namespace n on n.oid = c.relnamespace
left join pg_catalog.pg_attribute a on a.attrelid = c.oid and a.attnum > 0 and not a.attisdropped
where c.relkind in ('r', 'p', 'v', 'm', 'f') and not c.relispartition
  and n.nspname not in ('pg_catalog', 'information_schema') and n.nspname not like 'pg\\_toast%'
  and n.nspname not like 'pg\\_temp%'
order by n.nspname, c.relname, c.oid, a.attnum",
    foreign_keys:
        "select k.conname, n.nspname, c.relname, a.attname, fn.nspname, fc.relname, fa.attname, null
from pg_catalog.pg_constraint k
join pg_catalog.pg_class c on c.oid = k.conrelid
join pg_catalog.pg_namespace n on n.oid = c.relnamespace
join pg_catalog.pg_class fc on fc.oid = k.confrelid
join pg_catalog.pg_namespace fn on fn.oid = fc.relnamespace
cross join lateral unnest(k.conkey, k.confkey) with ordinality as u(own, target, place)
join pg_catalog.pg_attribute a on a.attrelid = k.conrelid and a.attnum = u.own
join pg_catalog.pg_attribute fa on fa.attrelid = k.confrelid and fa.attnum = u.target
where k.contype = 'f' and k.conparentid = 0
order by n.nspname, c.relname, k.conname, u.place",
    functions: Some(
        "select distinct n.nspname, p.proname
from pg_catalog.pg_proc p
join pg_catalog.pg_namespace n on n.oid = p.pronamespace
where n.nspname not in ('pg_catalog', 'information_schema')
order by 1, 2",
    ),
    types: Some(
        "select n.nspname, t.typname
from pg_catalog.pg_type t
join pg_catalog.pg_namespace n on n.oid = t.typnamespace
left join pg_catalog.pg_class c on c.oid = t.typrelid
where (t.typtype in ('e', 'd', 'r') or c.relkind = 'c')
  and n.nspname not in ('pg_catalog', 'information_schema')
order by 1, 2",
    ),
};

const MYSQL: Queries = Queries {
    current_schema: "select coalesce(database(), '')",
    columns: "select t.table_schema, t.table_name,
       case when t.table_type like '%VIEW' then 'view' else 'table' end,
       t.table_rows, c.column_name, c.column_type,
       case when c.is_nullable = 'YES' then 1 else 0 end,
       k.ordinal_position, null, null, c.extra like '%INVISIBLE%',
       case when c.extra like '%VIRTUAL GENERATED%' or c.extra like '%STORED GENERATED%'
            then 'computed'
            when c.extra like '%auto_increment%' then 'counter' end,
       null, null
from information_schema.tables t
left join information_schema.columns c
  on c.table_schema = t.table_schema and c.table_name = t.table_name
left join information_schema.key_column_usage k
  on k.table_schema = c.table_schema and k.table_name = c.table_name
  and k.column_name = c.column_name and k.constraint_name = 'PRIMARY'
where t.table_schema not in ('mysql', 'sys', 'information_schema', 'performance_schema')
order by t.table_schema, t.table_name, c.ordinal_position",
    foreign_keys: "select constraint_name, table_schema, table_name, column_name,
       referenced_table_schema, referenced_table_name, referenced_column_name, null
from information_schema.key_column_usage
where referenced_table_name is not null
order by table_schema, table_name, constraint_name, ordinal_position",
    functions: Some(
        "select routine_schema, routine_name from information_schema.routines
where routine_schema not in ('mysql', 'sys', 'information_schema', 'performance_schema')
order by routine_schema, routine_name",
    ),
    types: None,
};

const SQLITE: Queries = Queries {
    current_schema: "select 'main'",
    columns: "select 'main', t.name, t.type, null, c.name, lower(c.type),
       case when c.\"notnull\" = 0 and c.pk = 0 then 1 else 0 end,
       nullif(c.pk, 0), null, -- Older SQLite has no pragma_table_list. Only a table without a rowid has a primary key
       -- whose index does not lead to one
       t.type = 'table' and not exists (select 1 from pragma_index_list(t.name) i
         where i.origin = 'pk' and not exists (
           select 1 from pragma_index_xinfo(i.name) x where x.cid = -1)), null,
       case when c.hidden in (2, 3) then 'computed' end, null,
       exists (select 1 from pragma_table_xinfo(t.name) h where h.hidden = 1)
from sqlite_master t left join pragma_table_xinfo(t.name) c on c.hidden <> 1
where t.type in ('table', 'view') and t.name not like 'sqlite\\_%' escape '\\'
order by t.name, c.cid",
    // A foreign key without a column list points at the target's primary key.
    // No pragma tells the collation of a column
    foreign_keys: "select k.id, 'main', k.name, k.own, 'main', k.target, k.target_column,
       (select max(instr(lower(s.sql), 'collate') > 0) from sqlite_master s
         where s.type = 'table' and s.name collate nocase in (k.name, k.target))
from (select f.id, f.seq, t.name, f.\"from\" as own, f.\"table\" as target,
        coalesce(f.\"to\", (select p.name from pragma_table_info(f.\"table\") p where p.pk = f.seq + 1), '') as target_column
      from sqlite_master t join pragma_foreign_key_list(t.name) f
      where t.type = 'table') k
order by k.name, k.id, k.seq",
    functions: None,
    types: None,
};
