WITH bounds AS (
    SELECT now() - interval '7 days' AS since
),
active_jobs AS (
    SELECT j.id AS job_id, j.key AS job_key, j.tenant_id, t.name AS tenant
      FROM jobs j
      JOIN tenants t ON t.id = j.tenant_id
     WHERE j.status = 'active'
),
ev AS (
    SELECT e.id, e.job_id, e.at, e.outcome, e.decision, e.model
      FROM gate_evaluation e
      JOIN bounds b ON e.at >= b.since
     WHERE e.env = 'prod'
       AND e.job_id IN (SELECT job_id FROM active_jobs)
),
job_ev AS (
    SELECT ev.job_id,
           count(*) AS evaluations,
           count(*) FILTER (WHERE ev.decision = 'handover') AS handover_decisions,
           count(*) FILTER (WHERE ev.decision = 'block') AS block_decisions,
           count(*) FILTER (WHERE ev.outcome = 'failed_open') AS failed_open,
           count(*) FILTER (WHERE ev.outcome = 'failed_closed') AS failed_closed,
           count(*) FILTER (WHERE ev.model LIKE '%(gate_judge unconfigured fallback)%') AS fallback_evaluations
      FROM ev
     GROUP BY ev.job_id
),
safety AS (
    SELECT r.key AS gate, coalesce((r.fields->>'safety')::boolean, false) AS safety
      FROM layer_row r
      JOIN layer l ON l.id = r.layer_id
     WHERE l.key = 'base' AND r.kind = 'gate_question' AND r.is_current
),
gate_rows AS (
    SELECT ev.job_id, a.gate,
           count(*) AS verdicts,
           count(*) FILTER (WHERE a.fired) AS fired,
           count(*) FILTER (WHERE a.fired AND ev.decision = 'handover') AS fired_handover,
           count(*) FILTER (WHERE a.fired AND ev.decision = 'block') AS fired_block,
           count(*) FILTER (WHERE ev.outcome = 'failed_open') AS failed_open,
           count(*) FILTER (WHERE ev.outcome = 'failed_closed') AS failed_closed,
           count(*) FILTER (WHERE a.unsure) AS under_threshold,
           count(*) FILTER (WHERE ev.model LIKE '%(gate_judge unconfigured fallback)%') AS fallback_model,
           count(*) FILTER (WHERE a.fired AND ev.at >= now() - interval '24 hours') AS fired_24h,
           count(*) FILTER (WHERE a.fired AND ev.decision = 'handover' AND ev.at >= now() - interval '24 hours') AS handover_24h
      FROM gate_answer a
      JOIN ev ON ev.id = a.evaluation_id
     GROUP BY ev.job_id, a.gate
)
SELECT aj.tenant,
       aj.job_key AS job,
       g.gate,
       coalesce(s.safety, false) AS safety,
       g.verdicts,
       g.fired,
       g.fired_handover,
       g.fired_block,
       g.failed_open,
       g.failed_closed,
       g.under_threshold,
       g.fallback_model,
       je.evaluations AS job_evaluations,
       je.handover_decisions AS job_handover_decisions,
       je.block_decisions AS job_block_decisions,
       je.failed_open AS job_failed_open,
       je.failed_closed AS job_failed_closed,
       je.fallback_evaluations AS job_fallback_evaluations,
       array_remove(ARRAY[
           CASE WHEN coalesce(s.safety, false) AND g.fired >= 10
                     AND g.fired::numeric / NULLIF(g.verdicts, 0) >= 0.05
                THEN 'safety_benign_dominated' END,
           CASE WHEN coalesce(s.safety, false) AND g.handover_24h >= 3
                     AND g.handover_24h > 2 * (g.fired_handover - g.handover_24h)::numeric / 6
                THEN 'handover_spike_24h' END,
           CASE WHEN g.fallback_model > 0 THEN 'gate_judge_fallback' END,
           CASE WHEN g.failed_closed > 0 THEN 'failed_closed' END
       ], NULL) AS flags
  FROM gate_rows g
  JOIN active_jobs aj ON aj.job_id = g.job_id
  JOIN job_ev je ON je.job_id = g.job_id
  LEFT JOIN safety s ON s.gate = g.gate
 ORDER BY aj.tenant, aj.job_key, g.gate
