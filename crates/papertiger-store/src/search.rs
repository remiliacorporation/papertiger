//! Hybrid 3-stage engineering search:
//! 1. Exact identity fast-path (task handle, commit OID prefix, URL, exact tag)
//! 2. Dual FTS5 (`task_fts` + `event_fts`) with weighted BM25 + RRF fusion + optional `--near` boost
//! 3. Bounded Levenshtein fallback on typos when FTS is sparse
//!
//! Never bails on large match sets; always returns bounded, paginated, answer-first hits.

use std::collections::{HashMap, HashSet};

use papertiger_core::tokenizer::build_fts5_query;
use papertiger_core::{
    PtResult, QueryClass, SearchHit, SearchResult, TaskKind, TaskStatus, classify_query,
    levenshtein_bounded,
};
use rusqlite::{OptionalExtension, params};

use crate::query::{ListStatusFilter, resolve_optional_plan_id, truncate_inline};
use crate::{Store, map_sql_err};

#[derive(Debug, Clone, Default)]
pub struct SearchQuery {
    pub text: String,
    pub plan: Option<String>,
    pub status: Option<ListStatusFilter>,
    pub kind: Option<TaskKind>,
    pub near_seq: Option<i64>,
    pub include_events: bool,
    pub limit: usize,
    pub offset: usize,
}

struct RankedCandidate {
    task_id: i64,
    seq: i64,
    handle: String,
    plan: String,
    status: TaskStatus,
    title: String,
    match_source: String,
    excerpt: String,
    event_id: Option<i64>,
    score: f64,
}

impl Store {
    pub fn search(&self, query: &SearchQuery) -> PtResult<SearchResult> {
        let raw = query.text.trim();
        let limit = if query.limit == 0 {
            20
        } else {
            query.limit.min(200)
        };
        let offset = query.offset;

        if raw.is_empty() {
            return Ok(SearchResult {
                query: String::new(),
                total: 0,
                total_is_lower_bound: false,
                hits: Vec::new(),
                next_offset: None,
            });
        }

        let plan_id = resolve_optional_plan_id(&self.conn, query.plan.as_deref())?;
        let near_neighbors = match query.near_seq {
            Some(seq) => self.collect_near_neighbors(seq)?,
            None => HashMap::new(),
        };

        let mut candidates = HashMap::<i64, RankedCandidate>::new();
        let mut total_is_lower_bound = false;

        // Stage 1: Exact identity fast-path
        match classify_query(raw) {
            QueryClass::TaskHandle(seq) => {
                if let Some(c) =
                    self.fetch_task_candidate_by_seq(seq, plan_id, query, "handle", 100.0)?
                {
                    merge_candidate(&mut candidates, c);
                }
            }
            QueryClass::CommitPrefix(hex) => {
                let like = format!("{hex}%");
                let mut stmt = self
                    .conn
                    .prepare_cached(
                        "SELECT DISTINCT t.task_id, t.seq, t.kind, p.slug, t.status, t.title, ca.commit_oid
                         FROM commit_associations ca
                         JOIN tasks t ON t.task_id = ca.task_id
                         JOIN plans p ON p.plan_id = t.plan_id
                         WHERE ca.commit_oid LIKE ?1
                         ORDER BY t.seq DESC LIMIT 50",
                    )
                    .map_err(map_sql_err)?;
                let mut rows = stmt.query([&like]).map_err(map_sql_err)?;
                while let Some(r) = rows.next().map_err(map_sql_err)? {
                    if let Some(c) = build_filtered_candidate(
                        r.get(0).map_err(map_sql_err)?,
                        r.get(1).map_err(map_sql_err)?,
                        &r.get::<_, String>(2).map_err(map_sql_err)?,
                        r.get(3).map_err(map_sql_err)?,
                        &r.get::<_, String>(4).map_err(map_sql_err)?,
                        r.get(5).map_err(map_sql_err)?,
                        "commit",
                        format!(
                            "commit {}",
                            &r.get::<_, String>(6).map_err(map_sql_err)?[..12]
                        ),
                        None,
                        80.0,
                        plan_id,
                        query,
                        &self.conn,
                    )? {
                        merge_candidate(&mut candidates, c);
                    }
                }
            }
            QueryClass::Url(url) => {
                let like = format!("{url}%");
                let mut stmt = self
                    .conn
                    .prepare_cached(
                        "SELECT DISTINCT t.task_id, t.seq, t.kind, p.slug, t.status, t.title, er.locator
                         FROM external_references er
                         JOIN tasks t ON t.task_id = er.task_id
                         JOIN plans p ON p.plan_id = t.plan_id
                         WHERE er.locator LIKE ?1
                         LIMIT 50",
                    )
                    .map_err(map_sql_err)?;
                let mut rows = stmt.query([&like]).map_err(map_sql_err)?;
                while let Some(r) = rows.next().map_err(map_sql_err)? {
                    if let Some(c) = build_filtered_candidate(
                        r.get(0).map_err(map_sql_err)?,
                        r.get(1).map_err(map_sql_err)?,
                        &r.get::<_, String>(2).map_err(map_sql_err)?,
                        r.get(3).map_err(map_sql_err)?,
                        &r.get::<_, String>(4).map_err(map_sql_err)?,
                        r.get(5).map_err(map_sql_err)?,
                        "reference",
                        r.get(6).map_err(map_sql_err)?,
                        None,
                        80.0,
                        plan_id,
                        query,
                        &self.conn,
                    )? {
                        merge_candidate(&mut candidates, c);
                    }
                }
                // Also check shared GitHub remote URLs
                let mut stmt2 = self
                    .conn
                    .prepare_cached(
                        "SELECT DISTINCT t.task_id, t.seq, t.kind, p.slug, t.status, t.title, min(wb.remote_url)
                         FROM work_bindings wb
                         JOIN task_work_bindings twb ON twb.work_uid = wb.work_uid
                         JOIN tasks t ON t.task_id = twb.task_id
                         JOIN plans p ON p.plan_id = t.plan_id
                         WHERE wb.identity_state='confirmed' AND wb.remote_url LIKE ?1 GROUP BY t.task_id
                         LIMIT 50",
                    )
                    .map_err(map_sql_err)?;
                let mut rows2 = stmt2.query([&like]).map_err(map_sql_err)?;
                while let Some(r) = rows2.next().map_err(map_sql_err)? {
                    if let Some(c) = build_filtered_candidate(
                        r.get(0).map_err(map_sql_err)?,
                        r.get(1).map_err(map_sql_err)?,
                        &r.get::<_, String>(2).map_err(map_sql_err)?,
                        r.get(3).map_err(map_sql_err)?,
                        &r.get::<_, String>(4).map_err(map_sql_err)?,
                        r.get(5).map_err(map_sql_err)?,
                        "remote_url",
                        r.get::<_, Option<String>>(6)
                            .map_err(map_sql_err)?
                            .unwrap_or_default(),
                        None,
                        80.0,
                        plan_id,
                        query,
                        &self.conn,
                    )? {
                        merge_candidate(&mut candidates, c);
                    }
                }
            }
            QueryClass::Text(_) => {
                // Single-token exact tag boost
                if !raw.contains(char::is_whitespace) {
                    let lower_tag = raw.to_ascii_lowercase();
                    let mut stmt = self
                        .conn
                        .prepare_cached(
                            "SELECT t.task_id, t.seq, t.kind, p.slug, t.status, t.title
                             FROM task_tags tt
                             JOIN tasks t ON t.task_id = tt.task_id
                             JOIN plans p ON p.plan_id = t.plan_id
                             WHERE tt.tag = ?1
                             LIMIT 200",
                        )
                        .map_err(map_sql_err)?;
                    let mut rows = stmt.query([&lower_tag]).map_err(map_sql_err)?;
                    let mut rank = 0usize;
                    while let Some(r) = rows.next().map_err(map_sql_err)? {
                        rank += 1;
                        if let Some(c) = build_filtered_candidate(
                            r.get(0).map_err(map_sql_err)?,
                            r.get(1).map_err(map_sql_err)?,
                            &r.get::<_, String>(2).map_err(map_sql_err)?,
                            r.get(3).map_err(map_sql_err)?,
                            &r.get::<_, String>(4).map_err(map_sql_err)?,
                            r.get(5).map_err(map_sql_err)?,
                            "tag",
                            format!("tag:{lower_tag}"),
                            None,
                            2.0 / (60.0 + rank as f64),
                            plan_id,
                            query,
                            &self.conn,
                        )? {
                            merge_candidate(&mut candidates, c);
                        }
                    }
                }
            }
        }

        // Stage 2: Dual FTS5 search (`task_fts` + `event_fts`)
        let scan_cap = (offset + limit + 80).min(400) as i64;
        if let Some(fts_query) = build_fts5_query(raw) {
            // 2a. task_fts (BM25 weights: title=10, identifiers=6, tags=5, intent=3, result=2)
            {
                let mut stmt = self
                    .conn
                    .prepare_cached(
                        "SELECT t.task_id, t.seq, t.kind, p.slug, t.status, t.title,
                                COALESCE(NULLIF(t.result, ''), t.intent, t.title),
                                bm25(task_fts, 10.0, 6.0, 5.0, 3.0, 2.0) AS rank_score
                         FROM task_fts
                         JOIN tasks t ON t.task_id = task_fts.rowid
                         JOIN plans p ON p.plan_id = t.plan_id
                         WHERE task_fts MATCH ?1
                         ORDER BY rank_score ASC
                         LIMIT ?2",
                    )
                    .map_err(map_sql_err)?;
                if let Ok(mut rows) = stmt.query(params![fts_query, scan_cap]) {
                    let mut rank = 0usize;
                    while let Some(r) = rows.next().map_err(map_sql_err)? {
                        rank += 1;
                        let excerpt: String = r.get(6).map_err(map_sql_err)?;
                        if let Some(c) = build_filtered_candidate(
                            r.get(0).map_err(map_sql_err)?,
                            r.get(1).map_err(map_sql_err)?,
                            &r.get::<_, String>(2).map_err(map_sql_err)?,
                            r.get(3).map_err(map_sql_err)?,
                            &r.get::<_, String>(4).map_err(map_sql_err)?,
                            r.get(5).map_err(map_sql_err)?,
                            "task",
                            truncate_inline(&excerpt, 140),
                            None,
                            1.5 / (60.0 + rank as f64),
                            plan_id,
                            query,
                            &self.conn,
                        )? {
                            merge_candidate(&mut candidates, c);
                        }
                    }
                    if rank as i64 >= scan_cap {
                        total_is_lower_bound = true;
                    }
                }
            }

            // 2b. event_fts (notes & rationales) — fetch top matching events directly without full-table snippet recomputation
            if query.include_events || candidates.len() < limit + offset {
                let ev_cap = (offset + limit + 40).min(120) as i64;
                let mut stmt = self
                    .conn
                    .prepare_cached(
                        "SELECT t.task_id, t.seq, t.kind, p.slug, t.status, t.title,
                                event_fts.event_id,
                                event_fts.rationale
                         FROM event_fts
                         JOIN tasks t ON t.seq = event_fts.task_seq
                         JOIN plans p ON p.plan_id = t.plan_id
                         WHERE event_fts MATCH ?1
                         ORDER BY bm25(event_fts) ASC
                         LIMIT ?2",
                    )
                    .map_err(map_sql_err)?;
                if let Ok(mut rows) = stmt.query(params![fts_query, ev_cap]) {
                    let mut rank = 0usize;
                    let mut seen_event_tasks = HashSet::new();
                    while let Some(r) = rows.next().map_err(map_sql_err)? {
                        let tid: i64 = r.get(0).map_err(map_sql_err)?;
                        if !seen_event_tasks.insert(tid) {
                            continue;
                        }
                        rank += 1;
                        let eid: i64 = r.get(6).map_err(map_sql_err)?;
                        let rationale: String = r.get(7).map_err(map_sql_err)?;
                        if let Some(c) = build_filtered_candidate(
                            tid,
                            r.get(1).map_err(map_sql_err)?,
                            &r.get::<_, String>(2).map_err(map_sql_err)?,
                            r.get(3).map_err(map_sql_err)?,
                            &r.get::<_, String>(4).map_err(map_sql_err)?,
                            r.get(5).map_err(map_sql_err)?,
                            "note",
                            truncate_inline(&rationale, 140),
                            Some(eid),
                            1.0 / (60.0 + rank as f64),
                            plan_id,
                            query,
                            &self.conn,
                        )? {
                            merge_candidate(&mut candidates, c);
                        }
                    }
                    if rank as i64 >= ev_cap {
                        total_is_lower_bound = true;
                    }
                }
            }
        }

        // Stage 3: Bounded Levenshtein typo fallback when exact + FTS returned < 3 hits
        if candidates.len() < 3 && !raw.contains(char::is_whitespace) && raw.len() >= 4 {
            let needle = raw.to_ascii_lowercase();
            let max_dist = if needle.len() >= 7 { 2 } else { 1 };
            let mut stmt = self
                .conn
                .prepare_cached(
                    "SELECT t.task_id, t.seq, t.kind, p.slug, t.status, t.title
                     FROM tasks t JOIN plans p ON p.plan_id = t.plan_id
                     ORDER BY CASE t.status WHEN 'in_progress' THEN 0 WHEN 'proposed' THEN 1 ELSE 2 END, t.seq DESC
                     LIMIT 600",
                )
                .map_err(map_sql_err)?;
            let mut rows = stmt.query([]).map_err(map_sql_err)?;
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                let title: String = r.get(5).map_err(map_sql_err)?;
                let mut best_dist = None::<usize>;
                for lw in papertiger_core::tokenize_engineering(&title) {
                    if lw.len() < 4 || !lw.bytes().all(|b| b.is_ascii_alphanumeric()) {
                        continue;
                    }
                    if let Some(d) = levenshtein_bounded(&needle, &lw, max_dist) {
                        best_dist = Some(best_dist.map_or(d, |cur| cur.min(d)));
                    }
                }
                if let Some(dist) = best_dist
                    && let Some(c) = build_filtered_candidate(
                        r.get(0).map_err(map_sql_err)?,
                        r.get(1).map_err(map_sql_err)?,
                        &r.get::<_, String>(2).map_err(map_sql_err)?,
                        r.get(3).map_err(map_sql_err)?,
                        &r.get::<_, String>(4).map_err(map_sql_err)?,
                        title,
                        "fuzzy",
                        format!("typo match (edit distance {dist})"),
                        None,
                        0.005 / (1.0 + dist as f64),
                        plan_id,
                        query,
                        &self.conn,
                    )?
                {
                    merge_candidate(&mut candidates, c);
                }
            }
        }

        // Apply --near graph-proximity boost and slight open-task recency preference
        let mut ranked: Vec<RankedCandidate> = candidates
            .into_values()
            .map(|mut c| {
                if let Some(&boost) = near_neighbors.get(&c.task_id) {
                    c.score += boost;
                }
                if c.status.is_open() {
                    c.score *= 1.12;
                }
                c
            })
            .collect();

        ranked.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| b.seq.cmp(&a.seq)));

        let total = ranked.len();
        let page: Vec<SearchHit> = ranked
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|c| SearchHit {
                handle: c.handle,
                plan: c.plan,
                status: c.status,
                title: c.title,
                match_source: c.match_source,
                excerpt: c.excerpt,
                event_id: c.event_id,
            })
            .collect();

        let next_offset = if offset + page.len() < total {
            Some(offset + page.len())
        } else {
            None
        };

        Ok(SearchResult {
            query: raw.to_owned(),
            total,
            total_is_lower_bound,
            hits: page,
            next_offset,
        })
    }

    fn fetch_task_candidate_by_seq(
        &self,
        seq: i64,
        plan_id: Option<i64>,
        query: &SearchQuery,
        source: &str,
        score: f64,
    ) -> PtResult<Option<RankedCandidate>> {
        let row = self
            .conn
            .prepare_cached(
                "SELECT t.task_id, t.seq, t.kind, p.slug, t.status, t.title
                 FROM tasks t JOIN plans p ON p.plan_id = t.plan_id
                 WHERE t.seq = ?1",
            )
            .map_err(map_sql_err)?
            .query_row([seq], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })
            .optional()
            .map_err(map_sql_err)?;
        let Some((tid, s, k, plan, st, title)) = row else {
            return Ok(None);
        };
        build_filtered_candidate(
            tid,
            s,
            &k,
            plan,
            &st,
            title.clone(),
            source,
            title,
            None,
            score,
            plan_id,
            query,
            &self.conn,
        )
    }

    fn collect_near_neighbors(&self, seq: i64) -> PtResult<HashMap<i64, f64>> {
        let mut boost = HashMap::new();
        let row: Option<(i64, Option<i64>)> = self
            .conn
            .prepare_cached("SELECT task_id, parent_id FROM tasks WHERE seq=?1")
            .map_err(map_sql_err)?
            .query_row([seq], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()
            .map_err(map_sql_err)?;
        let Some((root_id, parent_id)) = row else {
            return Ok(boost);
        };
        boost.insert(root_id, 0.05);
        if let Some(pid) = parent_id {
            boost.insert(pid, 0.03);
            // Siblings
            let mut stmt = self
                .conn
                .prepare_cached("SELECT task_id FROM tasks WHERE parent_id=?1 LIMIT 64")
                .map_err(map_sql_err)?;
            let mut rows = stmt.query([pid]).map_err(map_sql_err)?;
            while let Some(r) = rows.next().map_err(map_sql_err)? {
                let id: i64 = r.get(0).map_err(map_sql_err)?;
                boost.entry(id).or_insert(0.015);
            }
        }
        // Children & 2-hop descendants
        let mut stmt = self
            .conn
            .prepare_cached(
                "WITH RECURSIVE sub(task_id, depth) AS (
                    SELECT task_id, 1 FROM tasks WHERE parent_id = ?1
                    UNION ALL
                    SELECT t.task_id, sub.depth + 1 FROM tasks t JOIN sub ON t.parent_id = sub.task_id WHERE sub.depth < 3
                 )
                 SELECT task_id, depth FROM sub LIMIT 128",
            )
            .map_err(map_sql_err)?;
        let mut rows = stmt.query([root_id]).map_err(map_sql_err)?;
        while let Some(r) = rows.next().map_err(map_sql_err)? {
            let id: i64 = r.get(0).map_err(map_sql_err)?;
            let depth: i64 = r.get(1).map_err(map_sql_err)?;
            boost.entry(id).or_insert(0.03 / depth as f64);
        }
        // Deps and dependents
        let mut stmt2 = self
            .conn
            .prepare_cached(
                "SELECT depends_on FROM deps WHERE task_id=?1
                 UNION
                 SELECT task_id FROM deps WHERE depends_on=?1",
            )
            .map_err(map_sql_err)?;
        let mut rows2 = stmt2.query([root_id]).map_err(map_sql_err)?;
        while let Some(r) = rows2.next().map_err(map_sql_err)? {
            let id: i64 = r.get(0).map_err(map_sql_err)?;
            boost.entry(id).or_insert(0.025);
        }
        Ok(boost)
    }
}

#[allow(clippy::too_many_arguments)]
fn build_filtered_candidate(
    task_id: i64,
    seq: i64,
    kind_s: &str,
    plan: String,
    status_s: &str,
    title: String,
    match_source: &str,
    excerpt: String,
    event_id: Option<i64>,
    score: f64,
    plan_id_filter: Option<i64>,
    query: &SearchQuery,
    conn: &rusqlite::Connection,
) -> PtResult<Option<RankedCandidate>> {
    if let Some(pid) = plan_id_filter {
        let actual_pid: i64 = conn
            .prepare_cached("SELECT plan_id FROM tasks WHERE task_id=?1")
            .map_err(map_sql_err)?
            .query_row([task_id], |r| r.get(0))
            .map_err(map_sql_err)?;
        if actual_pid != pid {
            return Ok(None);
        }
    }
    let kind = TaskKind::parse_any(kind_s)?;
    let status = TaskStatus::parse(status_s)?;
    if let Some(k) = query.kind
        && kind != k
    {
        return Ok(None);
    }
    match query.status {
        Some(ListStatusFilter::Unfinished) if !status.is_open() => return Ok(None),
        Some(ListStatusFilter::Exact(st)) if status != st => return Ok(None),
        _ => {}
    }

    Ok(Some(RankedCandidate {
        task_id,
        seq,
        handle: kind.format_handle(seq),
        plan,
        status,
        title,
        match_source: match_source.to_owned(),
        excerpt,
        event_id,
        score,
    }))
}

fn merge_candidate(map: &mut HashMap<i64, RankedCandidate>, incoming: RankedCandidate) {
    match map.get_mut(&incoming.task_id) {
        Some(existing) => {
            existing.score += incoming.score;
            if existing.match_source == "note" && incoming.match_source != "note" {
                existing.match_source = incoming.match_source;
                existing.excerpt = incoming.excerpt;
                existing.event_id = incoming.event_id;
            }
        }
        None => {
            map.insert(incoming.task_id, incoming);
        }
    }
}
