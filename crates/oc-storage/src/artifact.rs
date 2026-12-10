//! The `artifact` table (2.4.6 `core/src/artifact/sql.ts`): one row per published artifact, scoped to the project of
//! the location that created it. 2.4.6's `20261125001949_artifact` migration moved the KV `artifact:item:*` records
//! here; `20261125002931_artifact-provider` added `visibility`, `destination`, `manifest` and `receipt`.

use rusqlite::{params, OptionalExtension, Row};

use crate::db::Database;

/// The manifest column's default (`{ spa: false, bindings: [], crons: [] }`).
pub const DEFAULT_MANIFEST: &str = r#"{"spa":false,"bindings":[],"crons":[]}"#;

/// One `artifact` row. `manifest` and `receipt` are the JSON text the columns hold.
#[derive(Debug, Clone, PartialEq)]
pub struct ArtifactRow {
    pub id: String,
    pub project_id: String,
    /// The session that published it. No foreign key: deleting that session keeps the artifact.
    pub session_id: Option<String>,
    pub directory: String,
    pub provider: String,
    pub title: String,
    pub entry: String,
    pub url: String,
    /// Null for an artifact published before providers declared their audiences.
    pub visibility: Option<String>,
    /// Where the provider published it. Null for one published before destinations were pinned.
    pub destination: Option<String>,
    pub manifest: String,
    pub receipt: Option<String>,
    /// Milliseconds. Read as numbers: a row the migration copied from KV holds whatever JSON number the record had.
    pub time_created: f64,
    pub time_updated: f64,
}

const COLUMNS: &str = "id, project_id, session_id, directory, provider, title, entry, url, visibility, destination, \
                       manifest, receipt, time_created, time_updated";

fn row(r: &Row<'_>) -> rusqlite::Result<ArtifactRow> {
    Ok(ArtifactRow {
        id: r.get(0)?,
        project_id: r.get(1)?,
        session_id: r.get(2)?,
        directory: r.get(3)?,
        provider: r.get(4)?,
        title: r.get(5)?,
        entry: r.get(6)?,
        url: r.get(7)?,
        visibility: r.get(8)?,
        destination: r.get(9)?,
        manifest: r.get(10)?,
        receipt: r.get(11)?,
        time_created: r.get(12)?,
        time_updated: r.get(13)?,
    })
}

/// Stores a millisecond time as an integer when it is one, as the JavaScript driver binds a whole number.
fn time(v: f64) -> rusqlite::types::Value {
    if v.is_finite() && v.fract() == 0.0 && v.abs() < 9_007_199_254_740_992.0 {
        rusqlite::types::Value::Integer(v as i64)
    } else {
        rusqlite::types::Value::Real(v)
    }
}

impl Database {
    /// `Artifact.locate`: the directory an artifact was created in, whatever its project.
    pub fn artifact_locate(&self, id: &str) -> anyhow::Result<Option<String>> {
        Ok(self.with(|c| c.query_row("SELECT directory FROM artifact WHERE id = ?", [id], |r| r.get(0)).optional())?)
    }

    /// The row of `id` if it belongs to `project_id`.
    pub fn artifact_get(&self, id: &str, project_id: &str) -> anyhow::Result<Option<ArtifactRow>> {
        Ok(self.with(|c| {
            c.query_row(&format!("SELECT {COLUMNS} FROM artifact WHERE id = ? AND project_id = ?"), [id, project_id], row)
                .optional()
        })?)
    }

    /// A project's artifacts, optionally of one session and one provider, newest update first (`time_updated DESC,
    /// id DESC`).
    pub fn artifact_list(
        &self,
        project_id: &str,
        session_id: Option<&str>,
        provider: Option<&str>,
    ) -> anyhow::Result<Vec<ArtifactRow>> {
        Ok(self.with(|c| {
            let mut s = c.prepare(&format!(
                "SELECT {COLUMNS} FROM artifact WHERE project_id = ?1 AND (?2 IS NULL OR session_id = ?2) \
                 AND (?3 IS NULL OR provider = ?3) ORDER BY time_updated DESC, id DESC"
            ))?;
            let rows = s.query_map(params![project_id, session_id, provider], row)?.collect();
            rows
        })?)
    }

    pub fn artifact_insert(&self, a: &ArtifactRow) -> anyhow::Result<()> {
        self.with(|c| {
            c.execute(
                &format!("INSERT INTO artifact ({COLUMNS}) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"),
                params![
                    a.id,
                    a.project_id,
                    a.session_id,
                    a.directory,
                    a.provider,
                    a.title,
                    a.entry,
                    a.url,
                    a.visibility,
                    a.destination,
                    a.manifest,
                    a.receipt,
                    time(a.time_created),
                    time(a.time_updated),
                ],
            )
        })?;
        Ok(())
    }

    /// Writes what an update changes: session, title, entry, URL, visibility, destination, manifest, receipt and
    /// update time.
    pub fn artifact_update(&self, a: &ArtifactRow) -> anyhow::Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE artifact SET session_id = ?, title = ?, entry = ?, url = ?, visibility = ?, destination = ?, \
                 manifest = ?, receipt = ?, time_updated = ? WHERE id = ?",
                params![
                    a.session_id,
                    a.title,
                    a.entry,
                    a.url,
                    a.visibility,
                    a.destination,
                    a.manifest,
                    a.receipt,
                    time(a.time_updated),
                    a.id
                ],
            )
        })?;
        Ok(())
    }

    /// Pins an artifact to `destination` (or unpins it), as tests move a provider's destination.
    pub fn artifact_set_destination(&self, id: &str, destination: Option<&str>) -> anyhow::Result<()> {
        self.with(|c| c.execute("UPDATE artifact SET destination = ? WHERE id = ?", params![destination, id]))?;
        Ok(())
    }

    pub fn artifact_delete(&self, id: &str) -> anyhow::Result<()> {
        self.with(|c| c.execute("DELETE FROM artifact WHERE id = ?", [id]))?;
        Ok(())
    }
}
