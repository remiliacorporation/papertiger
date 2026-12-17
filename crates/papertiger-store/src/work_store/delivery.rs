//! Short durable transactions around a single, exclusive network drainer. The advisory
//! lock outlives every transaction. Only a new holder can declare an attempt abandoned.
use super::*;
use papertiger_core::{
    DeliveryStatus, Destination, ErrorCode, IdentityState, IssueKey, OutboxKind, OutboxPayload,
    OutboxState, RemoteReceipt, RepoRef,
};
use rusqlite::Transaction;
mod readback;
mod validation;
use validation::review;

pub struct DrainPermit {
    owner: String,
    _lock: Option<std::fs::File>,
    previous_sync: i64,
}
/// Single use. The transport cannot construct this capability by parsing an outbox row.
pub struct AuthorizedPost(OutboxPayload);
impl AuthorizedPost {
    pub fn payload(&self) -> &OutboxPayload {
        &self.0
    }
}
pub struct SendPermit {
    operation: String,
    token: String,
    owner: String,
    request: Option<AuthorizedPost>,
    digest: String,
    repo: RepoRef,
    endpoints: Option<(IssueKey, IssueKey)>,
}
impl SendPermit {
    pub fn take_request(&mut self) -> PtResult<AuthorizedPost> {
        self.request
            .take()
            .ok_or_else(|| PtError::invalid_state("attempt already consumed"))
    }
}
#[derive(PartialEq, Eq)]
pub struct SendCandidate {
    status: DeliveryStatus,
    source: WorkBinding,
    target: Option<WorkBinding>,
    receipt: Option<RemoteReceipt>,
}
impl SendCandidate {
    pub fn status(&self) -> &DeliveryStatus {
        &self.status
    }
    pub fn source(&self) -> &WorkBinding {
        &self.source
    }
    pub fn target(&self) -> Option<&WorkBinding> {
        self.target.as_ref()
    }
    pub fn receipt(&self) -> Option<&RemoteReceipt> {
        self.receipt.as_ref()
    }
}
fn stale() -> PtError {
    PtError::stale("delivery state changed; inspect sync and preview again")
}
fn one(n: usize) -> PtResult<()> {
    if n == 1 { Ok(()) } else { Err(stale()) }
}
fn binding(db: &Connection, id: i64) -> PtResult<WorkBinding> {
    single_binding(db, "binding_id=?1", [id])?.ok_or_else(stale)
}
fn issue(b: &WorkBinding) -> PtResult<IssueKey> {
    if b.identity_state != IdentityState::Confirmed {
        return Err(PtError::open_obligation("missing confirmed endpoint"));
    }
    let key = IssueKey {
        repository: RepoRef {
            id: b.repository_id.ok_or_else(stale)?,
            full_name: b.repository.clone(),
        },
        id: b.remote_issue_id.ok_or_else(stale)?,
        number: b.remote_number.ok_or_else(stale)?,
        node_id: b.remote_node_id.clone().ok_or_else(stale)?,
        url: b.remote_url.clone().ok_or_else(stale)?,
    };
    key.validate()?;
    Ok(key)
}
fn owner(db: &Connection, p: &DrainPermit) -> PtResult<()> {
    if !db.query_row("SELECT EXISTS(SELECT 1 FROM sync_drainer WHERE slot=1 AND owner=?1) AND NOT EXISTS(SELECT 1 FROM meta WHERE key='sync_restore_required')",[&p.owner],|r|r.get::<_,bool>(0)).map_err(map_sql_err)? || db.query_row("PRAGMA synchronous",[],|r|r.get::<_,i64>(0)).map_err(map_sql_err)?<2{return Err(PtError::busy("exclusive durable drain permit required"));}
    Ok(())
}
fn interrupted(db: &Connection) -> PtResult<()> {
    let now = now_rfc3339();
    db.execute("UPDATE sync_attempts SET result='uncertain',finished_at=?1,error='interrupted before receipt' WHERE token IN (SELECT attempt_token FROM sync_outbox WHERE state='sending')",[&now]).map_err(map_sql_err)?;
    db.execute("UPDATE sync_outbox SET state='uncertain',last_error='interrupted before receipt; verify identity',updated_at=?1 WHERE state='sending'",[&now]).map_err(map_sql_err)?;
    Ok(())
}
fn combine<T>(work: PtResult<T>, release: PtResult<()>) -> PtResult<T> {
    match (work, release) {
        (Ok(v), Ok(())) => Ok(v),
        (Err(e), Ok(())) | (Ok(_), Err(e)) => Err(e),
        (Err(e), Err(r)) => Err(PtError::internal(format!(
            "{e}; drain release also failed: {r}"
        ))),
    }
}

impl Store {
    fn drain_tx(&mut self, p: &DrainPermit) -> PtResult<Transaction<'_>> {
        let db = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        owner(&db, p)?;
        Ok(db)
    }
    pub fn begin_drain(&mut self, s: &SessionInfo) -> PtResult<DrainPermit> {
        self.ensure_work_writable()?;
        self.require_publication_enabled()?;
        let lock = self.lock_sync()?;
        let previous_sync = self
            .conn
            .query_row("PRAGMA synchronous", [], |r| r.get::<_, i64>(0))
            .map_err(map_sql_err)?;
        let p = DrainPermit {
            owner: new_uuid_v7(),
            _lock: lock,
            previous_sync,
        };
        self.conn
            .pragma_update(None, "synchronous", "FULL")
            .map_err(map_sql_err)?;
        let result = (|| {
            let db = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(map_sql_err)?;
            if p._lock.is_some() {
                // No live owner of this authority can exist under the canonical file lock.
                db.execute("DELETE FROM sync_drainer", [])
                    .map_err(map_sql_err)?;
            }
            let now = now_rfc3339();
            if db.execute("INSERT INTO sync_drainer(slot,owner,started_at) VALUES(1,?1,?2) ON CONFLICT(slot) DO NOTHING",params![p.owner,now]).map_err(map_sql_err)?!=1{return Err(PtError::busy("another delivery is active"));}
            owner(&db, &p)?;
            interrupted(&db)?;
            upsert_session(&db, s, &now)?;
            db.commit().map_err(map_sql_err)
        })();
        match result {
            Ok(()) => Ok(p),
            Err(e) => combine(
                Err(e),
                self.conn
                    .pragma_update(None, "synchronous", previous_sync)
                    .map_err(map_sql_err),
            ),
        }
    }
    pub fn end_drain(&mut self, p: DrainPermit) -> PtResult<()> {
        let result = (|| {
            let db = self.drain_tx(&p)?;
            interrupted(&db)?;
            one(db
                .execute(
                    "DELETE FROM sync_drainer WHERE slot=1 AND owner=?1",
                    [&p.owner],
                )
                .map_err(map_sql_err)?)?;
            db.commit().map_err(map_sql_err)
        })();
        combine(
            result,
            self.conn
                .pragma_update(None, "synchronous", p.previous_sync)
                .map_err(map_sql_err),
        )
    }
    pub fn with_drain<T>(
        &mut self,
        s: &SessionInfo,
        f: impl FnOnce(&mut Store, &DrainPermit) -> PtResult<T>,
    ) -> PtResult<T> {
        let p = self.begin_drain(s)?;
        let result = f(self, &p);
        combine(result, self.end_drain(p))
    }
    pub fn delivery_statuses(
        &self,
        repo: &str,
        digest: Option<&str>,
    ) -> PtResult<Vec<DeliveryStatus>> {
        let mut st=self.conn.prepare("SELECT q.operation_id,q.plan_digest,q.ordinal,q.op_kind,q.state,q.attempts,q.last_error FROM sync_outbox q JOIN work_bindings b USING(binding_id) WHERE b.repository=?1 AND (?2 IS NULL OR plan_digest=?2) ORDER BY q.plan_digest,q.ordinal,q.operation_id").map_err(map_sql_err)?;
        let mut rows = st.query(params![repo, digest]).map_err(map_sql_err)?;
        let mut result = vec![];
        while let Some(row) = rows.next().map_err(map_sql_err)? {
            result.push(status(row)?);
        }
        Ok(result)
    }
    pub fn send_candidate(&self, p: &DrainPermit, id: &str) -> PtResult<SendCandidate> {
        let db = self.conn.unchecked_transaction().map_err(map_sql_err)?;
        owner(&db, p)?;
        candidate(&db, id)
    }
    /// A hold can only retire an unsent operation, never reset an attempt or receipt.
    pub fn hold_delivery(
        &mut self,
        p: &DrainPermit,
        op: &SendCandidate,
        reason: DeliveryHold,
    ) -> PtResult<()> {
        let db = self.drain_tx(p)?;
        check_candidate(&db, op)?;
        hold(&db, op, reason)?;
        db.commit().map_err(map_sql_err)
    }
    /// This commit is the send linearization point. In particular no request bytes are
    /// returned to the adapter unless both authorization and the attempt are durable.
    pub fn claim_send(
        &mut self,
        p: &DrainPermit,
        op: &SendCandidate,
        dest: &Destination,
        fresh: Option<(&WorkObservation, &WorkObservation)>,
    ) -> PtResult<Option<SendPermit>> {
        let db = self.drain_tx(p)?;
        check_candidate(&db, op)?;
        if !op.status.state.unsent() || op.status.attempts != 0 {
            return Err(stale());
        }
        let payload = match review(&db, op, dest).and_then(|payload| {
            readback::check_preflight(&db, op, fresh)?;
            Ok(payload)
        }) {
            Ok(v) => v,
            Err(e) => {
                let reason = match e.code {
                    ErrorCode::Conflict => DeliveryHold::Review,
                    ErrorCode::OpenObligation => DeliveryHold::Endpoint,
                    ErrorCode::InvalidInput
                    | ErrorCode::StaleRevision
                    | ErrorCode::NotFound
                    | ErrorCode::LeakRefused => DeliveryHold::Stale,
                    _ => return Err(e),
                };
                hold(&db, op, reason)?;
                db.commit().map_err(map_sql_err)?;
                return Ok(None);
            }
        };
        let digest = payload.request_digest()?;
        let now = now_rfc3339();
        let token = new_uuid_v7();
        let operation = &op.status.operation_id;
        one(db.execute("UPDATE sync_outbox SET state='sending',attempts=attempts+1,attempt_token=?2,last_error=NULL,updated_at=?3 WHERE operation_id=?1 AND attempts=0 AND state IN ('pending','blocked','deferred')",params![operation,token,now]).map_err(map_sql_err)?)?;
        one(db.execute("INSERT INTO sync_attempts(operation_id,attempt,token,started_at,receipt_json) VALUES(?1,1,?2,?3,json_object('request_digest',?4))",params![operation,token,now,digest]).map_err(map_sql_err)?)?;
        refresh_work(&db, &op.source.work_uid)?;
        db.commit().map_err(map_sql_err)?;
        Ok(Some(SendPermit {
            operation: operation.clone(),
            token,
            owner: p.owner.clone(),
            digest,
            repo: dest.repo.clone(),
            endpoints: payload.endpoints().map(|(a, b)| (a.clone(), b.clone())),
            request: Some(AuthorizedPost(payload)),
        }))
    }
    pub fn record_receipt(
        &mut self,
        p: &DrainPermit,
        send: SendPermit,
        received: Option<IssueKey>,
    ) -> PtResult<()> {
        if send.owner != p.owner || send.request.is_some() {
            return Err(stale());
        }
        let db = self.drain_tx(p)?;
        let now = now_rfc3339();
        let receipt = match received {
            Some(issue) => {
                issue.validate()?;
                if issue.repository != send.repo
                    || send
                        .endpoints
                        .as_ref()
                        .is_some_and(|(key, _)| key != &issue)
                {
                    return Err(PtError::conflict("response identity mismatch"));
                }
                Some(serde_json::to_string(&RemoteReceipt {
                    issue,
                    target: send.endpoints.map(|(_, b)| b),
                    request_digest: send.digest.clone(),
                })?)
            }
            None => None,
        };
        let (state, reason) = if receipt.is_some() {
            ("received", None)
        } else {
            ("uncertain", Some("POST outcome unknown; do not retry"))
        };
        one(db.execute("UPDATE sync_outbox SET state=?3,remote_receipt=?4,last_error=?5,updated_at=?6 WHERE operation_id=?1 AND attempt_token=?2 AND state='sending'",params![send.operation,send.token,state,receipt,reason,now]).map_err(map_sql_err)?)?;
        one(db.execute("UPDATE sync_attempts SET result=?3,receipt_json=coalesce(?4,receipt_json),error=?5,finished_at=?6 WHERE operation_id=?1 AND token=?2 AND result IS NULL AND json_extract(receipt_json,'$.request_digest')=?7",params![send.operation,send.token,state,receipt,reason,now,send.digest]).map_err(map_sql_err)?)?;
        db.commit().map_err(map_sql_err)
    }
}

#[derive(Debug, Clone, Copy)]
pub enum DeliveryHold {
    Endpoint,
    Review,
    Stale,
    Observation,
    Destination,
}
fn hold(db: &Connection, op: &SendCandidate, reason: DeliveryHold) -> PtResult<()> {
    let (state, detail) = match reason {
        DeliveryHold::Endpoint => ("blocked", "missing endpoint; confirm issue identity first"),
        DeliveryHold::Review => (
            "deferred",
            "unsettled approval or conflict; review sync before applying",
        ),
        DeliveryHold::Observation => (
            "deferred",
            "incomplete or unsafe remote graph; refresh and review",
        ),
        DeliveryHold::Stale => (
            "quarantined",
            "approval, payload or policy changed; preview again",
        ),
        DeliveryHold::Destination => (
            "quarantined",
            "destination changed; review repository identity and visibility",
        ),
    };
    if !op.status.state.unsent() {
        return Err(stale());
    }
    if state == "quarantined" {
        db.execute("UPDATE sync_outbox SET state='quarantined',last_error=?2,updated_at=?3 WHERE plan_digest=?1 AND state IN ('pending','blocked','deferred')",params![op.status.plan_digest,detail,now_rfc3339()]).map_err(map_sql_err)?;
    } else {
        one(db.execute("UPDATE sync_outbox SET state=?2,last_error=?3,updated_at=?4 WHERE operation_id=?1 AND state IN ('pending','blocked','deferred')",params![op.status.operation_id,state,detail,now_rfc3339()]).map_err(map_sql_err)?)?;
    }
    Ok(())
}
fn status(row: &rusqlite::Row<'_>) -> PtResult<DeliveryStatus> {
    let text = |n: usize| row.get::<_, String>(n).map_err(map_sql_err);
    let kind = serde_json::from_value(serde_json::Value::String(text(3)?))?;
    let state = serde_json::from_value(serde_json::Value::String(text(4)?))?;
    let recovery=match (state,kind){
        (OutboxState::Uncertain,OutboxKind::CreateIssue)=>Some("Inspect issues; use intake OWNER/REPO#N --attach <task> --operation <operation> then confirm the snapshot. Never recreate.".into()),
        (OutboxState::Uncertain|OutboxState::Received,_)=>Some("Apply this plan for GET-only readback of this operation.".into()),
        (OutboxState::Sending,_)=>Some("Attempt already admitted; cannot recall an in-flight request.".into()),
        _=>None,
    };
    Ok(DeliveryStatus {
        operation_id: text(0)?,
        plan_digest: text(1)?,
        ordinal: row.get(2).map_err(map_sql_err)?,
        kind,
        state,
        attempts: row.get(5).map_err(map_sql_err)?,
        reason: row.get(6).map_err(map_sql_err)?,
        recovery,
    })
}
fn candidate(db: &Connection, id: &str) -> PtResult<SendCandidate> {
    let mut st=db.prepare("SELECT operation_id,plan_digest,ordinal,op_kind,state,attempts,last_error,binding_id,target_binding_id,remote_receipt FROM sync_outbox WHERE operation_id=?1").map_err(map_sql_err)?;
    let mut rows = st.query([id]).map_err(map_sql_err)?;
    let r = rows.next().map_err(map_sql_err)?.ok_or_else(stale)?;
    Ok(SendCandidate {
        status: status(r)?,
        source: binding(db, r.get(7).map_err(map_sql_err)?)?,
        target: r
            .get::<_, Option<i64>>(8)
            .map_err(map_sql_err)?
            .map(|id| binding(db, id))
            .transpose()?,
        receipt: r
            .get::<_, Option<String>>(9)
            .map_err(map_sql_err)?
            .map(|s| serde_json::from_str(&s))
            .transpose()?,
    })
}
fn check_candidate(db: &Connection, op: &SendCandidate) -> PtResult<()> {
    if &candidate(db, &op.status.operation_id)? != op {
        return Err(stale());
    }
    Ok(())
}
