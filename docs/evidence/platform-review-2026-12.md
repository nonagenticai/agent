# Platform review — 2026-12

The owner's assignment (2026-12-02): critically review the platform and its features, fully design and
implement what is needed, including every "not this lane" finding, and prove it. This is the code-level
register. Live UI findings are recorded per wave in the review's screenshots and the BDD suite; the final
attestation carries the proof ids.

Method: read-only audits of every console route area and the API clients it calls, one area per pass, looking
for four classes: (a) a control that is inert or disabled with no stated reason; (b) a handler that never
calls an API or ignores its input; (c) a list that ignores its own filter/search/sort; (d) copy that promises
behaviour the code does not have. A finding is fixed in this lane only when its test can fail first.

## Fixed in this lane

| id | sev | finding | fix |
|---|---|---|---|
| ER-01 | P2 | A failed erase wrote the journal's default empty step list, so an operator could not tell that artifacts and Keycloak users were already gone | `run()` appends into the caller's vec; the failure path journals it; a licences-down test proves the completed steps survive |
| C-01 | P1 | "Drop connection" called only the snapshot feed's `drop()`; both SSE streams kept delivering frames | the watcher exposes `drop()` with a generation guard; Operator drops all three |
| C-02 | P2 | Console text search matched topic/case/summary but not the activity sentence the row renders | `matches()` includes `plain(e)`; unit test |
| C-03 | P2 | Activity panel took only the case id; env/text/failures-only were ignored | it now receives the lane-filtered event set |
| PL-01 | P2 | Typing an option label silently disabled "Save question" (the label belongs to the Add-option form) | `dirty` and the button no longer count it |
| PL-02 | P2 | A tenant generator run without a tenant left Start enabled and posted `tenant_id: null` | Start is disabled with the reason the form prints; `start()` guards too |
| AD-01 | P1 | Provisioning Cancel was enabled for tenant admins though the API and the copy say super-admin-only | the button uses `superAdminAttrs` |
| AD-02 | P2 | A failed tool-catalog read was swallowed; "New procedure" opened with no tools and could not save | the failure is surfaced, the action is disabled with the reason, procedures stay readable |
| AD-03 | P2 | Read-only users got a "View" button that was disabled, so a procedure could never be read | the drawer opens; its fields are already disabled |
| AD-04 | P2 | Audit Clear and facet picks spread a CLEAR object without `before`, so the paging cursor was kept | `before: ''` is cleared with the rest |
| JB-01 | P1 | The channel credential fieldset's `{#if}{:else if}` made it unreachable; Telegram/Helpdesk bindings could never be added | it is a plain `{#if}` |
| JB-02 | P2 | "Allowed origins (empty = any)" contradicted the edge, which admits only the hosted test page | the copy names the hosted test page |
| JB-03 | P2 | The jobs page called the region a "placeholder (recorded, selects nothing)" while the job's region selects its sub-layers | the label is `region` (D111) |
| PV-01 | P2 | The routing map promised "you decide … where it runs", but no provider form could declare a region | the drawer now sends the region the API already accepted; the map and banner use it |
| PV-02 | P2 | On the platform's own tenant the Agent-use provider/model selects and Bind stayed enabled | they are disabled with the reason; `hosting === 'internal'` |
| GR-01 | P2 | The Conflicts section could never be collapsed (`open={conflictsOpen \|\| !!conflictCount}`) | `bind:open`, opened only when the count first rises |
| GR-02 | P2 | `?stale=selection` hard-coded the loaded timestamp forever; Approve kept failing `selection_changed` | the hook is one-shot and clears the param; "Reload the selection" clears it too |
| GR-03 | P2 | "Save threshold" had no dirty/range guard; `type="button"` bypassed min/max and an empty field wrote 0 | Save needs a changed, in-range value; the reason is on the button |
| KN-01 | P2 | A failed platform-pack read hid pack pinning silently | the failure is named with a Retry |
| KN-02 | P2 | With the store tree unavailable, a required unbound kind still said "No matching store — create one" | it says the store list is unavailable |
| RT-01 | P1 | A failed `/agent-fleet` read crashed the agents page (`configState(a.prod, fleet!, …)`) | the counts are guarded; the per-row cells already were |
| RT-02 | P2 | The buses read-only note named `tenant_admin`; the gate and the API contract use `operator` | the note names the operator role |
| RT-03 | P2 | The toolsets "Grant" action can only be refused (tenants may only narrow a grant) | replaced by an explanation; no dead action |
| JN-01 | P2 | The readiness primary labelled "Cut a release" only navigated to Release | it says "Go to Release" |
| JN-02 | P2 | Hiding, relabelling or extending left the release-gate verdict stale | `write()` refreshes both resources |
| JN-03 | P2 | Relabel wrote a refinement even when the label was unchanged | Save requires a change |
| JN-04 | P2 | "Add extension" submitted empty key/label; its inputs were editable for read-only users | key and label required; inputs gated |
| JN-05 | P2 | The journey promised asking customers for required inputs (the KYC ruling forbids it) | resolves from the customer's own data; never asks |
| CA-01 | P2 | The conversations sub promised "every conversation" while only one page is fetched | it names the page |
| CA-02 | P2 | A resolved case with a non-agent owner rendered as a live handover | the closed status wins |
| CA-03 | P2 | The calm empty state claimed staff cannot hold an open case | it names the assigned-staff case |

## P3 — fixed in the 2026-12-02 completion pass

Every row below was fixed in this lane; the change is at the surface the row names (console counts follow their
own filter; disabled controls state their reason; frozen clocks tick; lists page; copy matches the code). Two
exceptions, reasoned: **C-07 was not a defect** — `api().agentFleet()` is called by the agents page, so nothing
was removed; **PL-03** has no cost model for the description/industry in the estimate, so the panel now states
that the range comes from packaged runs and the form's choices are not part of it (an invented model would be
worse than the honest basis). AD-07's busy integration now titles the control with the reason.

Console: C-04 "Working"/"Waiting" both select the live lane; C-05 phase counts ignore the env filter; C-06
Drop disabled without a stated reason; C-07 `agentFleet` route has no caller; C-08 agent statuses keep
polling while paused; C-09 Inspector "Raw" shows the derived entry, not the raw one.
Platform: PL-03 the generator estimate ignores industry/department/job/description; PL-04 Delete question is
hard-disabled and its permission result is dead; PL-05 a locked threshold and PL-06 a retired-parent
Restore give no reason; PL-07 tenant pagination counts the unfiltered page; PL-08 create-tenant submit is
disabled for non-super-admins without a title.
Admin: AD-05 "Send test message" gives no reason without a Telegram test channel; AD-06 company Save
conditions are unexplained; AD-07 a busy integration blanks every title; AD-08 the users page's `now` is
frozen at mount.
Jobs: JB-04 discovery kind/decided counts ignore the other filter; JB-05 read-only discovery weights are
disabled without a hint; JB-06 a locked industry input has no title; JB-07 the sources page's `now` is frozen;
JB-08 the discovery import select renders blank beside the shown import.
Providers: PV-03 the routing map's click does not focus the route; PV-04 `?tab` is read once; PV-05
Use-for edits are excluded from `dirty`; PV-06 a refresh overwrites unsaved use selections; PV-07 the
systems catalogue's text is seeded once; PV-08 the slots save toast always claims a model change.
Gates/release: GR-04 gate provenance chips contradict the "read-only template" line; GR-05 "Included" is a
checked disabled box; GR-06 History claims "every release" but renders one page; GR-07 gates review is
enabled with no gates; GR-08 the tool-point playground evaluates a blank tool name.
Ontology/knowledge: KN-03 rule impact failures are silent; KN-04 hand-edited facts keep a stale picked chip;
KN-05 valueless-rule copy contradicts Try it; KN-06 the procedures empty state conflates "none" with
"filtered out"; KN-07 "Show hidden" is disabled without a title; KN-08 ontology inputs are role-disabled
without a title; KN-09 the coverage matrix's "set its languages" is a dead end.
Runtime: RT-04 the tools "Cannot run yet" filter counts prod or test while its tile counts prod only; RT-05
toolsets render the raw `max W` enum; RT-06 the agents test meter's denominator differs from its caption; RT-07
the tools tile promises a customer confirmation the drawer contradicts; RT-08 dead-letter case links use
`correlation_id` instead of the stream's case identity; RT-09 AgentFlow says the assistant role is off in v1
while the job configures it.
Journey: JN-06 the activity rename saves unchanged; JN-07 a no-op Save card closes silently; JN-08 the
analytics empty state names the job when only the window is empty; JN-09 an empty handover series inverts the
y-axis; JN-10 the readiness "Fix" link stays enabled for read-only users.
Cases: CA-04 a quiet poll leaves earlier rows marked fresh; CA-05 the Live button's copy ignores a `?before=`
page; CA-06 an unknown latency renders "No answer within 0 ms".

## Completion audit — 2026-12-02 (queues, knowledge, shared cards)

The three areas the first pass left un-audited. Method unchanged: one area per pass, four lenses.

| id | sev | finding | fix |
|---|---|---|---|
| QU-01 | P2 | The operation-calls body sat inside the 30-day stats LoadState, so the all-time "needs a person" unknown-outcome queue and the call log never rendered when stats was empty or failed | the all-time queue renders outside the stats state |
| QU-02 | P2 | Tasks polling stopped whenever a read returned no non-terminal task, so an empty open inbox never noticed a task starting; no manual refresh | the poll always re-arms; a Refresh control |
| QU-03 | P3 | `after` was omitted from the operation-calls refresh effect's tracked reads, so a URL change that only moves the 30-day window did not reload | `after` is a tracked read |
| QU-04 | P3 | "See failed calls" set `outcome: error` but left `handling`, so an active handling filter hid the calls it claimed to show | it clears `handling` |
| QU-05 | P3 | A failed route write's row error was never cleared by a later successful save | a success deletes the row error |
| KN-10 | P2 | Kind-scope search was disabled for a root it never asks for: the root select is hidden in that scope, yet submit required a root | submit gates on the root only in tree scope |
| KN-11 | P3 | The stores Documents list was never re-read after an upload, so "documents appear here once it completes" never happened | upload completion re-reads the selected store's documents |
| KN-12 | P3 | ModelCard copy claimed a model change is saved to every job's draft and goes live on publish, contradicting the manual per-job rebuild/accept flow | copy states the per-job rebuild and accept |
| KN-13 | P3 | The search result panel reported the live form's beam/min-score, so later edits rewrote the result's stated routing | the result carries a snapshot of the settings it used |
| KN-14 | P3 | A failed kinds read became an empty picker with no error or retry, indistinguishable from "no kinds" | the failure is shown with a Retry |
| SC-01 | P2 | A failed draft-summary read was swallowed as the normal "no summary yet" state while the bar still promised saves go to a draft | an alert with Retry |
| SC-02 | P3 | `Card` rendered `actions` only inside `{#if title}`, so a card with actions and no title silently lost those controls | actions render whenever provided |
