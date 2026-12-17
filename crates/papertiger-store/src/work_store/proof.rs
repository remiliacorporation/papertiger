use super::*;

pub(crate) const MANAGED: &str = "public-obligations";
pub(super) fn invalidate_obligations(db: &Connection, c: &WorkContract) -> PtResult<()> {
    let digest = c.obligation_digest();
    let (task,prior,gate):(i64,Option<String>,Option<i64>)=db.query_row("SELECT task_id,proof_digest,proof_gate_id FROM work_items JOIN task_work_bindings USING(work_uid) WHERE work_uid=?1",[&c.uid],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).map_err(map_sql_err)?;
    if prior.as_ref() == Some(&digest) {
        return Ok(());
    }
    let requirement = format!(
        "Review public obligations {digest}; checks and required proof (data only): {}",
        serde_json::json!([c.verification, c.proof])
    );
    let id = if let Some(id) = gate {
        if db.execute("UPDATE gates SET status='open',resolution_receipt_id=NULL,evidence_locator=NULL,evidence_sha256=NULL,note=NULL,resolved_at=NULL,requirement=?1 WHERE task_id=?2 AND gate_id=?3",params![requirement,task,id]).map_err(map_sql_err)?!=1{return Err(PtError::conflict("managed proof gate missing"));}
        id
    } else {
        db.query_row("INSERT INTO gates(task_id,name,kind,requirement) VALUES(?1,?2,'review',?3) RETURNING gate_id",params![task,MANAGED,requirement],|r|r.get(0)).map_err(map_sql_err)?
    };
    db.execute("UPDATE work_items SET proof_digest=?1,proof_epoch=proof_epoch+1,proof_gate_id=?2 WHERE work_uid=?3",params![digest,id,c.uid]).map_err(map_sql_err)?;
    Ok(())
}
pub(crate) fn require_current(db: &Connection, task: i64) -> PtResult<()> {
    if db.query_row("SELECT EXISTS(SELECT 1 FROM task_work_bindings t JOIN work_items w USING(work_uid) WHERE t.task_id=?1 AND w.proof_gate_id IS NOT NULL AND NOT EXISTS(SELECT 1 FROM gates g JOIN evidence_receipts r ON r.receipt_id=g.resolution_receipt_id WHERE g.gate_id=w.proof_gate_id AND g.task_id=t.task_id AND g.status='resolved' AND r.task_id=t.task_id AND r.gate_name=g.name AND r.work_proof_digest=w.proof_digest AND r.work_proof_epoch=w.proof_epoch AND r.outcome='pass' AND r.subject_commit IS NOT NULL))",[task],|r|r.get::<_,bool>(0)).map_err(map_sql_err)?{return Err(PtError::open_obligation("fresh passing public obligation review required"));}
    Ok(())
}
