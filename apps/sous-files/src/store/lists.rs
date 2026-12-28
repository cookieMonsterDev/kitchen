//! Pages of the uploads, jobs and events of one API key, the newest first.

#[cfg(test)]
mod tests;

use sqlx::{
    Any, AssertSqlSafe, Connection, Row,
    any::{AnyArguments, AnyRow},
    query::Query,
};

use super::{
    Store, StoreError,
    events::{self, event_from_row},
    jobs::{self, job_from_row},
    uploads::{self, upload_from_row},
};
use crate::model::{Event, EventStatus, EventType, Job, JobStatus, Listed, Upload, UploadStatus};

/// Most rows that a page looks at to find those that match. The rest is for the next page, so that
/// filters without an index of their own cannot make a request slow.
pub const MAX_EXAMINED: u32 = 2000;

/// Which part of a list to read.
#[derive(Clone, Debug)]
pub struct PageRequest {
    pub limit: u32,
    /// Only what is older than this ID.
    pub before: Option<String>,
}

#[derive(Debug)]
pub struct Page<T> {
    pub items: Vec<T>,
    /// The ID before which the next page starts. There can be one even when `items` has fewer than the
    /// limit.
    pub next: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct UploadFilter {
    pub status: Option<UploadStatus>,
    pub bucket: Option<String>,
    pub owner: Option<String>,
    pub external_id: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct JobFilter {
    pub status: Option<JobStatus>,
    pub bucket: Option<String>,
    pub upload_id: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct EventFilter {
    pub status: Option<EventStatus>,
    pub kind: Option<EventType>,
    pub upload_id: Option<String>,
}

/// A column and the text it must have.
type Condition = (&'static str, String);

/// Where the rows of a list are.
pub(super) struct List {
    table: &'static str,
    columns: &'static str,
    api_key_id: String,
    /// Each is what one search in an index finds. Together they have every row that can be in the
    /// list, and none twice.
    searches: Vec<Vec<Condition>>,
    /// What remains to be compared in the rows that were found.
    filters: Vec<Condition>,
}

impl Store {
    pub async fn list_uploads(
        &self,
        api_key_id: &str,
        filter: UploadFilter,
        page: PageRequest,
    ) -> Result<Page<Upload>, StoreError> {
        let list = List::of_uploads(api_key_id, filter);
        self.read_page(list, page, upload_from_row).await
    }

    pub async fn list_jobs(
        &self,
        api_key_id: &str,
        filter: JobFilter,
        page: PageRequest,
    ) -> Result<Page<Listed<Job>>, StoreError> {
        let list = List::of_jobs(api_key_id, filter);
        self.read_page(list, page, |row| listed(row, job_from_row))
            .await
    }

    pub async fn list_events(
        &self,
        api_key_id: &str,
        filter: EventFilter,
        page: PageRequest,
    ) -> Result<Page<Listed<Event>>, StoreError> {
        let list = List::of_events(api_key_id, filter);
        self.read_page(list, page, |row| listed(row, event_from_row))
            .await
    }

    async fn read_page<T>(
        &self,
        list: List,
        page: PageRequest,
        from_row: impl Fn(&AnyRow) -> sqlx::Result<T>,
    ) -> Result<Page<T>, StoreError> {
        self.read(async |connection| {
            // One more than the page has shows whether there is another one.
            if list.filters.is_empty() {
                let rows = list
                    .rows(&page, page.limit + 1)
                    .query()
                    .fetch_all(connection);
                return page_from_rows(&rows.await?, &page, from_row);
            }
            // Both queries see the same moment. A row whose status changes in between could otherwise
            // be missing from every page.
            let mut snapshot = connection.begin_with(self.engine.begin_read()).await?;
            let rows = list
                .rows(&page, MAX_EXAMINED)
                .query()
                .fetch_all(&mut *snapshot);
            let mut found = page_from_rows(&rows.await?, &page, from_row)?;
            if found.next.is_none() {
                let last = list
                    .last_examined(&page)
                    .query()
                    .fetch_optional(&mut *snapshot);
                found.next = last.await?.map(|row| row.try_get("id")).transpose()?;
            }
            Ok(found)
        })
        .await
    }
}

impl List {
    pub(super) fn of_uploads(api_key_id: &str, filter: UploadFilter) -> Self {
        let status = filter.status.map(UploadStatus::as_str);
        let external_id = filter
            .external_id
            .map(|id| vec![of_api_key(api_key_id), ("external_id", id)]);
        Self {
            table: "uploads",
            columns: uploads::COLUMNS,
            api_key_id: api_key_id.to_owned(),
            searches: by_status(api_key_id, status, UploadStatus::TEXTS),
            filters: given([("bucket", filter.bucket), ("owner", filter.owner)]),
        }
        .search_instead(external_id, status)
    }

    pub(super) fn of_jobs(api_key_id: &str, filter: JobFilter) -> Self {
        let status = filter.status.map(JobStatus::as_str);
        let upload_id = filter.upload_id.map(|id| vec![("upload_id", id)]);
        Self {
            table: "jobs",
            columns: jobs::COLUMNS,
            api_key_id: api_key_id.to_owned(),
            searches: by_status(api_key_id, status, JobStatus::TEXTS),
            filters: given([("bucket", filter.bucket)]),
        }
        .search_instead(upload_id, status)
    }

    pub(super) fn of_events(api_key_id: &str, filter: EventFilter) -> Self {
        let status = filter.status.map(EventStatus::as_str);
        let upload_id = filter.upload_id.map(|id| vec![("upload_id", id)]);
        let kind = filter.kind.map(|kind| kind.as_str().to_owned());
        Self {
            table: "events",
            columns: events::COLUMNS,
            api_key_id: api_key_id.to_owned(),
            searches: by_status(api_key_id, status, EventStatus::TEXTS),
            filters: given([("type", kind)]),
        }
        .search_instead(upload_id, status)
    }

    /// With the ID of something that has few rows, searches only for that, and compares the rest. The
    /// API key is always part of that: in a search for `upload_id`, the planner of the database could
    /// prefer the index with all rows of the API key.
    fn search_instead(mut self, search: Option<Vec<Condition>>, status: Option<&str>) -> Self {
        if let Some(search) = search {
            self.searches = vec![search];
            self.filters.push(of_api_key(&self.api_key_id));
            self.filters
                .extend(status.map(|status| ("status", status.to_owned())));
        }
        self
    }

    /// The newest of the `examined` rows that match all filters, and one more than the page has.
    ///
    /// The filters are compared in a query for each row. As conditions of the whole query, they would
    /// let the planner of the database read all rows of the API key or of the table instead.
    pub(super) fn rows(&self, page: &PageRequest, examined: u32) -> Statement {
        let mut statement = Statement::default();
        let mut ids = self.newest_ids(&mut statement, page, examined);
        let (table, columns, limit) = (self.table, self.columns, page.limit + 1);
        if !self.filters.is_empty() {
            let filters: Vec<_> = self
                .filters
                .iter()
                .map(|(column, value)| format!("{column} = {}", statement.value(value)))
                .collect();
            let filters = filters.join(" AND ");
            ids = format!(
                "SELECT id FROM ({ids}) AS newest WHERE \
                 (SELECT {filters} FROM {table} AS examined WHERE examined.id = newest.id) \
                 ORDER BY id DESC LIMIT {limit}"
            );
        }
        statement.sql =
            format!("SELECT {columns} FROM {table} WHERE id IN ({ids}) ORDER BY id DESC");
        statement
    }

    /// The oldest row that [`Self::rows`] looks at, if there can be older ones. In a search for the
    /// upload of another API key there is none, because the ID would show that the upload exists.
    pub(super) fn last_examined(&self, page: &PageRequest) -> Statement {
        let mut statement = Statement::default();
        let ids = self.newest_ids(&mut statement, page, MAX_EXAMINED);
        let (table, skipped) = (self.table, MAX_EXAMINED - 1);
        let api_key_id = statement.value(&self.api_key_id);
        statement.sql = format!(
            "SELECT id FROM ({ids} OFFSET {skipped}) AS last WHERE \
             (SELECT api_key_id = {api_key_id} FROM {table} AS examined WHERE examined.id = last.id)"
        );
        statement
    }

    /// A query for the IDs of this many rows that the searches find. Each search ends by itself, so
    /// the planner of the database cannot choose to look at the rows of other API keys instead.
    fn newest_ids(&self, statement: &mut Statement, page: &PageRequest, count: u32) -> String {
        let table = self.table;
        let mut searches = Vec::new();
        for (number, conditions) in self.searches.iter().enumerate() {
            let mut conditions: Vec<_> = conditions
                .iter()
                .map(|(column, value)| format!("{column} = {}", statement.value(value)))
                .collect();
            if let Some(before) = &page.before {
                conditions.push(format!("id < {}", statement.value(before)));
            }
            let conditions = conditions.join(" AND ");
            searches.push(format!(
                "SELECT id FROM (SELECT id FROM {table} WHERE {conditions} \
                 ORDER BY id DESC LIMIT {count}) AS search_{number}"
            ));
        }
        let searches = searches.join(" UNION ALL ");
        format!("SELECT id FROM ({searches}) AS found ORDER BY id DESC LIMIT {count}")
    }
}

/// A query with its values.
#[derive(Default)]
pub(super) struct Statement {
    pub(super) sql: String,
    values: Vec<String>,
}

impl Statement {
    /// The placeholder for a value.
    fn value(&mut self, value: &str) -> String {
        self.values.push(value.to_owned());
        format!("${}", self.values.len())
    }

    /// There are many combinations of filters, and lists are read rarely. So these queries do not take
    /// the place of others in the cache of the connection.
    fn query(self) -> Query<'static, Any, AnyArguments> {
        let query = sqlx::query(AssertSqlSafe(self.sql)).persistent(false);
        self.values.into_iter().fold(query, Query::bind)
    }
}

fn of_api_key(api_key_id: &str) -> Condition {
    ("api_key_id", api_key_id.to_owned())
}

/// The indexes start with the API key and the status, and then have the ID.
fn by_status(api_key_id: &str, wanted: Option<&str>, all: &[&str]) -> Vec<Vec<Condition>> {
    let statuses = wanted.as_ref().map_or(all, std::slice::from_ref);
    let search = |&status: &&str| vec![of_api_key(api_key_id), ("status", status.to_owned())];
    statuses.iter().map(search).collect()
}

/// The filters that a request has.
fn given<const COUNT: usize>(filters: [(&'static str, Option<String>); COUNT]) -> Vec<Condition> {
    let filters = filters.into_iter();
    filters
        .filter_map(|(column, value)| Some((column, value?)))
        .collect()
}

fn page_from_rows<T>(
    rows: &[AnyRow],
    page: &PageRequest,
    from_row: impl Fn(&AnyRow) -> sqlx::Result<T>,
) -> sqlx::Result<Page<T>> {
    let shown = &rows[..rows.len().min(page.limit as usize)];
    let next = match shown.last() {
        Some(last) if rows.len() > shown.len() => Some(last.try_get("id")?),
        _ => None,
    };
    Ok(Page {
        items: shown.iter().map(from_row).collect::<sqlx::Result<_>>()?,
        next,
    })
}

fn listed<T>(
    row: &AnyRow,
    from_row: impl Fn(&AnyRow) -> sqlx::Result<T>,
) -> sqlx::Result<Listed<T>> {
    Ok(Listed {
        item: from_row(row)?,
        upload_id: row.try_get("upload_id")?,
    })
}
