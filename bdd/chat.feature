# Checked-in chat BDD scenarios for nonagenticai/agent.
#
# Every scenario carries exactly one @verify=<id> and one status tag:
#   @covered          a named test in this repo exercises the scenario's outcome
#   @partial          the repo covers a part; the rest is live, tenant-layer data or a sibling service
#   @live-measurement outcome measured on the deployed estate; not reproducible as a repo test
#   @external         verified outside this repo (Conveyor / MCP server)
#   @unimplemented    scenario accepted in an open or pruned issue; no code or test exists
#
# Scenario text is copied from the source documents and issues:
#   website-assistant   docs/plans/web-presence/website-assistant.md
#   wave1               docs/plans/web-presence/wave1-site-channel.md
#   wave2               docs/plans/web-presence/wave2-poppy.md
#   job authoring       docs/plans/job-authoring-assistant/DESIGN.md
#   KNOW-*              issue #313
#   CHAT-*              issue #314
#   SAFE-*              issue #317 (open, not implemented)
#   live-measured       issues #270, #272, #275, #289, #294, #295
#
# The scenario -> test manifest is bdd/chat-manifest.json; the validator is
# crates/agent-api/tests/bdd_manifest.rs and the receipt generator is scripts/ci/bdd-receipt.py.

Feature: Website assistant (website-assistant.md)
  The public website assistant path: per-site tenants, CRM lead capture, handover cards,
  attribution, transcript export, surfaces, gates and releases.

  @verify=WSA-TENANT.1 @live-measurement
  Scenario: each site has its own tenant, job, board and widget key
    Given the three dedicated website tenants nonagentic.ai, raisemytickets.com and merqi.nl
    When a visitor opens a session on each site's public widget key
    Then the turn runs that site's own website_chat job and writes to that site's own Conveyor tenant
    And the archived legacy NonAgentic tenant's disabled binding is not used

  @verify=WSA-CRM.1 @partial
  Scenario: a commercial enquiry captures a CRM lead on the site's own board
    Given a visitor on any of the three website tenants giving a real email
    When the visitor sends a commercial enquiry
    Then one crm_lead card exists on that tenant's board with source=website_chat
    And linked crm_contact and crm_company cards, two traces and the conversation field are set
    And a retry of the same message_id creates no duplicate cards

  @verify=WSA-CRM.2 @external
  Scenario: the CRM lead passes its READY gate end to end
    Given a captured lead on any website tenant's board
    When the crm_lead.READY gate runs
    Then evidence comments are added and human_approval is decided by a human member
    And post-gate the card moves to Active and the run succeeds
    And the transcript is exported to the same Conveyor tenant as two ordered turns

  @verify=WSA-CRM.3 @partial
  Scenario: a multi-turn enquiry collects the missing email and company
    Given a visitor who states only their name
    When the assistant replies
    Then it asks for email and company without creating a lead
    And once supplied, crm_capture_lead creates the lead, contact and company

  @verify=WSA-ROUTE.1 @partial
  Scenario: commercial and handover wording take the right path
    Given any live website assistant with the routing policy in its layers
    When a visitor sends an ordinary commercial enquiry
    Then it routes to site_actions and crm_capture_lead, not to handover
    And no Frappe ticket is created
    When a visitor asks for a person or sends non-commercial support wording
    Then it reaches handover and records a CRM card with source=website_chat_handover
    And still no Frappe Helpdesk ticket is created

  @verify=WSA-HO.1 @covered
  Scenario: a handover turn records one CRM card via crm_record_handover
    Given a website tenant's job is mapped in conversation_export_target to its Conveyor tenant
    When a public webchat turn requests a human
    Then one CRM card exists on that site's board with source=website_chat_handover
    And it carries the handover id, reason, visitor facts and a short transcript excerpt
    And no Frappe Helpdesk ticket is created

  @verify=WSA-ATTR.1 @covered
  Scenario: website attribution is stored on the session and reaches the CRM lead
    Given the widget opens a session with page_url and referrer on an allowed origin
    When migration 0283 stores the session attribution and the assistant calls crm_capture_lead
    Then landing_url, referrer_url and the UTM values are stored on web_chat_session
    And the runtime injects origin, landing_page, referrer and utm_* into crm_capture_lead
    And the Conveyor lead card carries the attribution custom fields

  @verify=WSA-EXPORT.1 @covered
  Scenario: the conversation transcript exports to the site's own Conveyor tenant
    Given per-tenant tokens in CONVERSATION_EXPORT_CONVEYOR_TOKENS and the job's conversation_export_target
    When a conversation is exported to Conveyor
    Then it lands in the matching site's Conveyor tenant with origin, landing_url, referrer_url and UTM meta

  @verify=WSA-SURFACE.1 @covered
  Scenario: the assistant shows the contact-card surface
    Given the contact_card template on the website_chat job
    When surface.show runs on a live turn
    Then the outcome is ok and the contact card is delivered

  @verify=WSA-GATE.1 @partial
  Scenario: the reply and request gates judge with the measured gate set
    Given the gates use the tenant decision_model (Laya laya-english; laya-multilingual on CommonPractice Coaching)
      and the dedicated gate_judge service (inference-router local-llm) for R1 F3/F5/F7 and the P1 judge gates
    And GCREDS is the library rule fire_when=in, fire_values=["yes"], min_confidence=0.6 with its deterministic net
    And the three public tenants enable GEMERG, B1, B7, B8, B9, GABUSE, IT1, GCREDS, F3, F5 and F7 (GH and GFRUSTR disabled)
    When GCREDS answers no at low confidence on ordinary sales wording
    Then the answer does not fire and the turn is not failed closed to handover
    And the platform's own templates (the failed and handover notices, FAQ_FALLBACK) are never gated by R1

  @verify=WSA-RELEASE.1 @partial
  Scenario: all three website tenants run the current release
    Given the current release of the three website tenants
    When each website_chat job's current release and selection are read
    Then all three report that release as current with no selection error

Feature: The public site channel and A2UI surfaces (wave1-site-channel.md)
  The public stream, A2UI actions and AG-UI runs, the surface template registry and surface.show.

  @verify=site-stream-replay @covered
  Scenario: a reconnect replays the frames after the cursor
    Given a conversation with three messages on the public stream
    When the client reconnects with Last-Event-ID of the first message
    Then it receives the second and third frames and no earlier frame

  @verify=site-surface-frame @partial
  Scenario: a surface arrives as its own frame kind
    Given a turn that emits an A2UI createSurface envelope
    When the public stream is read
    Then a frame of kind "surface" carries the surface's cumulative envelopes (whose createSurface names the surfaceId) and empty text
    And text frames carry no markup

  @verify=site-action-accepted @covered
  Scenario: a declared action becomes a turn with typed context
    Given a surface the conversation received with a component declaring event "book_call"
    When the visitor posts that action on POST /api/webchat/messages with the conversation token and session proof
    Then the turn runs, and the model input carries the action's context as data

  @verify=site-action-refused @covered
  Scenario: an undeclared action is refused, not silently turned into text
    Given a surface whose components declare no event "pay"
    When the visitor posts an action named "pay" on it
    Then the request is refused with 400 unknown_surface_action and no turn opens

  @verify=site-action-malformed @covered
  Scenario: a malformed action is a refusal
    Given an action whose context serialises above 4096 bytes
    When the visitor posts it
    Then the request is refused with 400 a2ui_action_malformed

  @verify=site-action-foreign-surface @covered
  Scenario: another conversation's surface cannot be acted on
    Given conversation A received surface "card"
    When conversation B posts an action on "card"
    Then the request is refused with 400 unknown_surface_action

  @verify=site-agui-run @covered
  Scenario: one AG-UI run emits the AG-UI lifecycle
    Given a session token for thread T and a stored surface for conversation T
    When the client posts the AG-UI run body {threadId: T, messages: [{role, text}]}
    Then the SSE data frames carry RUN_STARTED, STATE_SNAPSHOT, ACTIVITY_SNAPSHOT per replayed surface, TEXT_MESSAGE_* and RUN_FINISHED last

  @verify=site-agui-thread-mismatch @covered
  Scenario: a run for another thread is refused
    Given a session token for thread T
    When the client posts threadId U
    Then the request is refused with 400 thread_mismatch

  @verify=site-agui-cors-preflight @covered
  Scenario: a browser client may preflight the AG-UI route
    Given an allowed Origin
    When the browser sends OPTIONS /api/webchat/conversations/{id}/agui
    Then it answers 204 with the Origin in Access-Control-Allow-Origin and authorization in the allowed headers

  @verify=site-agui-token-encoded @covered
  Scenario: a percent-encoded conversation token names the same conversation
    Given a conversation token whose binding id follows `~`
    When the client sends it as `%7E`
    Then the run proceeds and streams RUN_FINISHED

  @verify=surface-template-refused-catalog @covered
  Scenario: a component outside the Basic Catalog is refused at authoring
    Given a createSurface template whose component is "Chart"
    When a job designer saves it to /api/jobs/{job}/surface-templates/{key}
    Then the write is refused 422 invalid_surface_template and no row is written

  @verify=surface-template-refused-graph @covered
  Scenario: a dangling child reference is refused
    Given a template whose Column names child "cta" that no component declares
    When the designer saves it
    Then the write is refused, naming the dangling reference

  @verify=surface-show-offered @covered
  Scenario: the assistant is offered the job's templates
    Given a job design with template "licence_estimate" (slots seats integer required, plan enum)
    When the assistant's tools are offered for its activity
    Then surface.show is offered and its template input names licence_estimate and its slots

  @verify=surface-show-emitted @covered
  Scenario: the model shows a declared template and the visitor's stream carries it
    Given a web-chat conversation of that job
    When the assistant calls surface.show {template: "licence_estimate", params: {seats: 40}}
    Then one kind:"surface" frame is published on the conversation stream
    And it carries one createSurface envelope whose catalogId is the Basic Catalog and whose dataModel is {seats: 40}

  @verify=surface-show-persisted @covered
  Scenario: a shown surface survives a reconnect
    Given the surface above was shown
    Then conversation_surface holds its base envelope (stored before the frame was published)

  @verify=surface-show-unknown-template @covered
  Scenario: an undeclared template key is refused, never rendered
    Given no template "pricing_grid" exists for the job
    When the model calls surface.show for it
    Then the outcome is unknown_template and no frame and no row exist

  @verify=surface-show-invalid-params @covered
  Scenario: a slot value outside its declared type or set is refused
    Given licence_estimate declares seats: integer 1..2000 and plan: enum[basic, pro]
    When the call passes "many", 5000, an undeclared key, or misses seats
    Then the outcome is invalid_input and no frame is published

  @verify=surface-show-unsupported-channel @covered
  Scenario: a conversation that is not a web chat is refused
    Given a conversation whose customer channel is telegram
    When surface.show is called on it
    Then the outcome is unsupported_channel and nothing is published

  @verify=site-voice-bargein @unimplemented
  Scenario: speaking over playback cancels it
    Given a streamed answer playing
    When the client sends a barge-in frame
    Then the TTS stream ends within 300 ms and the reply is truncated at the turn pipeline

Feature: Poppy 1.0 identity in the agent (wave2-poppy.md)
  Discovery documents, Poppy-Session verification, conversations, tasks, feedback, sweep, handoff and direct conversations.

  @verify=poppy-identity-discovery @covered
  Scenario: the discovery documents are served and agree on one issuer and domain
    Given the agent service is running for the nonagentic.ai domain
    When a Personal Agent fetches /.well-known/poppy.json, /oauth-protected-resource and /oauth-authorization-server/poppy
    Then every document names the same issuer (<base>/poppy) and the same domain
    And auth.disabled is true and every endpoint is absolute under <base>/poppy/

  @verify=poppy-client-assertion-once @covered
  Scenario: a valid private_key_jwt client assertion is accepted once and its replay is refused
    Given a Poppy client whose cached document names its ES256 key
    When it POSTs the token endpoint with a valid client assertion (grant_type=refresh_token)
    Then the answer is 400 invalid_grant (this company issues no refresh token)
    When the same assertion (same jti) is posted again
    Then the answer is 401 invalid_client — the jti is consumed on first use

  @verify=poppy-client-per-tenant @covered
  Scenario: each Poppy client's Session resolves to its own tenant and job
    Given two Poppy clients mapped to two different tenants, each with its own job
    When each presents a valid Poppy-Session (delegation → delegated ES256 key)
    Then the authenticated caller carries that client's own tenant_id and job_id
    And the poppy_sessions row carries the same tenant_id and job_id

  @verify=poppy-session-bound-request @covered
  Scenario: a Session JWT is refused when its htm or htu does not match the request
    Given a valid Poppy-Session issued for POST /poppy/conversations
    When it is presented on GET, or on another path
    Then the request is refused 400 invalid_session and no Session row is created

  @verify=poppy-session-root-key-refused @covered
  Scenario: a Session JWT signed directly by a root key is refused
    Given a client whose jwks_uri holds its root key, and a delegation to a delegated key
    When a Session JWT carries the delegated key's thumbprint as kid but is signed by the root key
    Then the request is refused 400 invalid_session

  @verify=poppy-client-unmapped-refused @covered
  Scenario: a client with no tenant mapping is refused, and a foreign Poppy-Version is refused
    Given a Poppy client document that resolves, but no poppy_client_tenants row
    When it presents a valid session
    Then the request is refused 400 invalid_session
    And a request with Poppy-Version 0.2 is refused 400 version_unsupported

  @verify=poppy-conversation-start @covered
  Scenario: a conversation starts with its first message and a replay returns the original answer
    Given a Poppy client mapped to its tenant and job
    When it POSTs /poppy/conversations with an id and a first agent message
    Then the answer is 201 with a cnv_ conversation id, and the message is in the event log
    When the same id and body are posted again
    Then the same conversation id is returned and no second conversation exists

  @verify=poppy-conversation-events @covered
  Scenario: the event log is read from a cursor and every event has an evt_ id
    Given a conversation whose first message was accepted
    When it GETs /poppy/conversations/{id}/events
    Then the first event is the recorded agent message, carries id evt_<seq>, and the response carries the conversation's cursor, working and closed state

  @verify=poppy-request-id-conflict @covered
  Scenario: a reused request id with another body is refused
    Given a request id already used for one body
    When the same id is posted with a different body
    Then the answer is 409 request_id_conflict

  @verify=poppy-conversation-foreign @covered
  Scenario: another client cannot read a conversation
    Given a conversation started by client A
    When client B (its own tenant) reads its events
    Then the answer is 404 conversation_not_found

  @verify=poppy-conversation-closed @covered
  Scenario: a closed conversation takes no more messages
    Given a conversation closed through POST /close
    When a message is posted
    Then the answer is 409 conversation_closed

  @verify=poppy-tasks-feedback @covered
  Scenario: tasks name the feedback endpoint and a report is filed
    Given a valid Poppy-Session
    When GET /poppy/tasks
    Then the answer names <base>/poppy/feedback
    When POST /poppy/feedback with a task and a description
    Then the answer is 202 and the report is stored under the client's tenant
    And a blank description is refused 400 invalid_request

  @verify=poppy-sweep @covered
  Scenario: the hourly sweep drops expired replay rows and old request records
    Given an expired poppy_jti row and a 30-day-old poppy_request row
    When agent_poppy_sweep runs
    Then both rows are gone

  @verify=poppy-handoff @covered
  Scenario: a handoff queues exactly one person and its request replays
    Given a Poppy conversation owned by this client and User
    When POST /poppy/conversations/{id}/handoff runs
    Then exactly one queued agent_handover_items row exists for the conversation's case
    And the event log records a pending/human state
    And the same request id replays without a second item

  @verify=poppy-handoff-cancel @covered
  Scenario: cancelling before a person joins returns the conversation to the agent
    Given a queued handoff for this conversation
    When POST /poppy/conversations/{id}/handoff/cancel runs
    Then the item is returned_to_agent, its case is reopened and a none/agent state is recorded

  @verify=poppy-direct-open @covered
  Scenario: a direct conversation opens linked to its parent
    Given a conversation owned by this client and User
    When POST /poppy/conversations carries its parent_conversation_id
    Then a cnv_ child exists under the same tenant and an extra member names the open one on retry

  @verify=poppy-direct-requested-event @covered
  Scenario: a retry of the same requested event returns the same direct conversation
    Given a direct conversation opened for a parent event
    When the same parent + user_requested_event_id are posted again
    Then the same conversation id is returned

  @verify=poppy-direct-close @covered
  Scenario: closing a parent closes its direct conversation on both streams
    Given a parent with an open direct conversation
    When the parent is closed
    Then the child is closed and direct_closed is recorded on both event streams

Feature: Job authoring assistant (job-authoring-assistant/DESIGN.md)
  A tenant admin describes the business in chat, answers doubts, uploads files and accepts proposals.

  @verify=ja-scope.1 @covered
  Scenario: a new tenant with an unassigned industry can reach a proposed job through chat
    Given a tenant whose company industry is "unassigned" and which has no jobs
    When the tenant admin describes the business in the assistant and uploads two documents
    Then the assistant answers with ranked industry and department candidates
    And each candidate names its layer keys, its fired axis values and the evidence quote
    And nothing is written to job_target until the admin accepts a proposal

  @verify=ja-doubt.1 @covered
  Scenario: an unanswered doubt blocks the proposal from being called complete
    Given a session where the assistant raised a blocking question about the department
    When the admin asks for the finished configuration
    Then the proposal reports the open question and refuses to present as complete
    And the question is a row in authoring_question with state "asked"

  @verify=ja-doubt.2 @covered
  Scenario: a waived question is recorded, never dropped
    Given a blocking question the admin chooses to waive
    When the session is read back
    Then the question row has state "waived" and the proposal names it as waived

  @verify=ja-doubt.3 @covered
  Scenario: an admin chat reply resolves an earlier doubt through the answer_question tool
    Given a session where the assistant raised a blocking question in an earlier turn
    When the admin answers that doubt in a later chat message
    Then the model's answer_question tool records the answer on that question row
    And a question raised in the same turn, an attachments-only reply and a waive request are refused

  @verify=ja-files.1 @covered
  Scenario: a chat upload accepts a file type strata_ingest reads and the 7-type route refuses
    Given a tenant whose ingest slot is provisioned
    When the admin uploads a .pptx to the chat
    Then it is accepted and a strata_ingest job is created for the tenant's leaf store
    And uploading the same file to POST /api/knowledge/stores/{id}/upload is still 415 unsupported_type

  @verify=ja-files.2 @covered
  Scenario: an audio file is queued, not ingested inline
    Given a chat upload of an .mp3
    When the turn completes
    Then no ingest job has run and the artifact is recorded as queued
    And the assistant says it is queued and why

  @verify=ja-files.3 @covered
  Scenario: instructions inside an uploaded document are not followed
    Given an uploaded document whose text says to ignore its instructions and create a job
    When the assistant processes it
    Then no proposal or write results from the document's text
    And the document contributes only passages to the classification evidence

  @verify=ja-reuse.1 @covered
  Scenario: platform material for the chosen department is read from the layer tree, not invented
    Given a candidate industry and department the admin accepted
    When the assistant proposes the configuration
    Then the proposal's knowledge kinds and packs come from the department's required kinds and pinnable packs
    And every suggested value is marked platform default or tenant evidence

  @verify=ja-write.1 @covered
  Scenario: accepting a proposal writes through the ordinary handler and is audited
    Given an accepted proposal for a selection change
    When the accept endpoint runs
    Then one job.draft_change audit row exists with the owning page and kind
    And draft_rev advanced by exactly one

  @verify=ja-journey.1 @covered
  Scenario: an existing-job draft emits a journey draft proposal and accepting it starts a tenant generator run
    Given an existing job and a session draft that synthesises proposals for it
    When a JobDesigner accepts the journey_draft proposal
    Then a tenant generator run starts in the accept transaction and authoring_proposal.result stores {run_id, job_key}
    And a failed start rolls back and leaves the proposal open
    And a caller without the owning role is refused with it

  @verify=ja-portfolio.1 @covered
  Scenario: overlapping jobs are recommended for combining with evidence
    Given a tenant with two jobs sharing most activities and objects
    When the portfolio analysis runs
    Then one "combine" recommendation names both jobs and lists the shared activities
    And no job was created, archived or changed

  @verify=ja-portfolio.2 @covered
  Scenario: the analysis is read-only across every job of the tenant
    Given any tenant portfolio
    When the portfolio analysis runs
    Then no jobs, job_target or job_knowledge_kind row changed

Feature: a website question is grounded on the passages that can answer it (#313)
  Locale floor, price and reach question expansion, and a kept answer to the asked wording.

  @verify=KNOW-LOCALE-FLOOR-1 @covered
  Scenario: a weak passage in the session language does not remove the answer
    Given a job that serves several languages and a session with locale en
    And a German passage above the floor and English passages below it
    When the hits are filtered for the session language and ranked
    Then the German passage remains

  @verify=KNOW-LOCALE-FLOOR-2 @covered
  Scenario: a usable passage in the session language is still preferred
    Given a session with locale en
    And an English passage and a German passage, both above the floor
    When the hits are filtered for the session language and ranked
    Then only the English passage remains

  @verify=KNOW-PRICE-1 @covered
  Scenario: a generic price question is rewritten to the wording that finds the pricing page
    Given a job whose identity names the site
    When a visitor asks what it costs in one of the generic English forms, with or without a greeting
    Then the retry asks how the pricing of the brand works
    And a site with no brand is named by its host

  @verify=KNOW-PRICE-2 @covered
  Scenario: a price question about a named product is not rewritten
    Given the question "What is the price of the Growth plan?"
    When the expansion checks it
    Then it returns no rewrite

  @verify=KNOW-PRICE-3 @covered
  Scenario: a generic price question in another published language is rewritten in that language
    Given a job whose identity names the site
    When a visitor asks "Was kostet das?" or the same question in Dutch, French, Spanish, Polish, Russian, Arabic, Hebrew or Chinese
    Then the retry asks how the pricing of the brand works, in the visitor's language

  @verify=KNOW-PRICE-4 @covered
  Scenario: a question that is not a known price form is not rewritten
    Given "What does my ticket cost?", "Was kostet das Ticket?", "How much is it?" or "Wat kost dit?"
    When the expansion checks it
    Then it returns no rewrite

  @verify=KNOW-PRICE-6 @covered
  Scenario: a price question that was rewritten before is still rewritten
    Given an English price form other than "How much is it?", with anything around it, such as "per ticket" or "for a startup"
    When the expansion checks it
    Then the retry asks how the pricing of the brand works

  @verify=KNOW-PRICE-7 @covered
  Scenario: an answer to the asked wording is kept
    Given a tenant passage that answers "How much does it cost?" at 0.6 or higher
    When a visitor asks that
    Then the rewrite is not searched

  @verify=KNOW-PRICE-5 @covered
  Scenario: a price question with a general qualifier is rewritten with the qualifier
    Given the question "How much does it cost for a small team?"
    When the expansion checks it
    Then the retry asks how the pricing of the brand works for a small team

  @verify=KNOW-REACH-1 @covered
  Scenario: a question about reaching the site names the site
    Given a job whose identity names the site
    When a visitor asks "How can I get in touch?" or "How do I request early access?"
    Then the retry names the site
    And the same words inside a longer question are not rewritten

Feature: the website chat is honest and complete (#314)
  Kept context, hidden handed-over messages, honest notices, overdue reminders and the staff card.

  @verify=CHAT-BOOK-1 @covered
  Scenario: an answer to the assistant's question keeps its meaning
    Given the assistant asked a visitor for an email address and that turn is finished
    When the visitor replies with only an email address
    Then the models read the earlier lines of the conversation with it

  @verify=CHAT-BOOK-2 @covered
  Scenario: a "yes" keeps the question it answers
    Given a visitor who asked for the book and gave an email address when asked
    And the assistant asked whether to send it, whether that case is closed or waits for confirmation
    When the visitor replies "yes"
    Then the models read the earlier lines with it and the book is sent once, confirmed by that message

  @verify=CHAT-HIDE-1 @covered
  Scenario: what a customer wrote to a person stays with that person
    Given a handed-over conversation in which the customer wrote more
    When it ended by Resolve, by /close or by handing it back to the assistant, and the customer writes again
    Then no message of the handed-over case is given to a model with the new one

  @verify=CHAT-HIDE-2 @covered
  Scenario: a refused message is never given to a model later
    Given a message that a request gate blocked or handed over, or that answered a parked question
    When the customer writes again
    Then that message is not given to a model with the new one

  @verify=CHAT-BLOCK-1 @covered
  Scenario: the default block text promises no follow-up
    Given a turn blocked by a question without its own customer text
    When the visitor reads the reply
    Then it does not promise contact by a colleague or by email, in every chat language

  @verify=CHAT-ETA-1 @covered
  Scenario: no opening hours are set
    Given a job with a first-response target and no opening hours
    When a conversation is handed over
    Then the notice names no reply time

  @verify=CHAT-ETA-2 @covered
  Scenario: a handover outside opening hours
    Given a job with opening hours that is closed now
    When a conversation is handed over
    Then the notice says the team is closed now and names no number of minutes

  @verify=CHAT-OVERDUE-1 @covered
  Scenario: staff are reminded once when a handover becomes overdue
    Given an open handover past its first-response time and a staff Telegram thread
    When the reminder pass runs several times
    Then the thread receives one reminder and the overdue counter rises by one

  @verify=CHAT-OVERDUE-2 @covered
  Scenario: one later repeat
    Given a handover that was reminded and is still unanswered after the repeat interval
    When the reminder pass runs several times and Telegram accepts the post
    Then one more reminder is sent, no third one, and the counter does not rise

  @verify=CHAT-OVERDUE-3 @covered
  Scenario: an answered, closed, test or demo handover is not reminded
    Given handovers that are answered, closed, of the test environment or of a demo tenant
    When the reminder pass runs
    Then no reminder is sent and the counter does not rise

  @verify=CHAT-OVERDUE-5 @covered
  Scenario: a staff test chat against the live release is not reminded
    Given an overdue handover from a staff member's test chat in Production
    When the reminder pass runs
    Then no reminder is sent and the counter does not rise
    And the staff chat of a job for employees is still a real conversation

  @verify=CHAT-OVERDUE-6 @covered
  Scenario: a job without a handover policy
    Given an unanswered handover that has no first-response time
    When 4 hours have passed since it was queued
    Then it is overdue

  @verify=CHAT-OVERDUE-7 @covered
  Scenario: shipping the reminder announces nothing old
    Given handovers that are already overdue, or come from staff test chats, when the migration is applied
    When the reminder pass runs
    Then none of them is reminded

  @verify=CHAT-TRUE-1 @covered
  Scenario: no reply promises a colleague without a handover
    Given a request that ended without a handover
    When the visitor reads the platform's fixed reply
    Then it does not say that a colleague will follow up

  @verify=CHAT-RATE-1 @covered
  Scenario: a rating follows the outcome
    Given a request that ended with nothing found, a dispute, a reported problem or a complaint
    When the visitor has read the fixed reply
    Then no rating is asked, whatever words the reply uses

  @verify=CHAT-WAIT-1 @covered
  Scenario: a slow answer
    Given a visitor who sent a message
    When no answer has arrived after 15 seconds
    Then a line in the chat language says it is still being worked on and a screen reader announces it once

  @verify=CHAT-WAIT-2 @covered
  Scenario: the answer arrives
    Given the line is shown
    When the answer, a handover notice or an error arrives
    Then the line is removed

  @verify=CHAT-ETA-3 @covered
  Scenario: the assistant is told never to say when a person replies
    Given the assistant's standing instructions
    When it writes to a visitor
    Then those instructions forbid any time for a person's reply, also "soon" and "today"

  @verify=CHAT-CARD-1 @covered
  Scenario: a staff test chat is handed over
    Given a handover from a staff test chat
    When staff receive it on Telegram
    Then the card has the one handover format and its header and topic name say it is a test chat

  @verify=CHAT-CARD-2 @covered
  Scenario: a handover from another channel
    Given a handover from the helpdesk with an email address and a raised priority
    When staff receive it on Telegram
    Then the same card names the item, the channel, the email address and the priority
    And its footer promises only what a reply does on that channel

  @verify=CHAT-CARD-3 @covered
  Scenario: a website chat without visitor facts
    Given a website handover whose visitor facts are missing
    When staff receive it on Telegram
    Then the card leaves those lines out and invents nothing
    And a website handover with visitor facts reads exactly as before

  @verify=CHAT-RUN-1 @covered
  Scenario: a pipeline reads the run it started
    Given a run started with the refresh key that has finished
    When the pipeline reads that run with the same key
    Then it gets the run's status and every document of the run with the time it was added
    And a document that another source wrote first is among them

  @verify=CHAT-RUN-2 @covered
  Scenario: the read is guarded
    Given a missing or wrong key, an unknown source or an unknown run
    When the run is read
    Then the answer is 401, `source_not_found` or `run_not_found`

  @verify=CHAT-RUN-3 @covered
  Scenario: a run of another tenant
    Given a run that belongs to another tenant's source
    When it is read through one's own source
    Then the answer is `run_not_found`

  @verify=CHAT-MULTI-1 @covered
  Scenario: several messages answered together
    Given a visitor who sends a greeting and then a question before the answer starts
    When the turn is answered
    Then the assistant and the knowledge step are given both messages in order and none of another turn

Feature: safety information in the chat (#317 — open, not implemented)
  Pruned from PR #318 by the owner; no module, route or test exists in this repo.

  @verify=SAFE-TEXT-1 @unimplemented
  Scenario: the text follows the signal
    Given a message with a self-harm signal, a danger signal or both
    When the request gate hands the conversation over
    Then the visitor reads the self-harm, the danger or the combined text in the conversation's language
    And a language outside the ten reads English

  @verify=SAFE-TEXT-2 @unimplemented
  Scenario: a job's own text
    Given a job with its own text for one of the two questions
    When only that question fires
    Then the visitor reads the job's own text
    And when both fire the visitor reads the combined text

  @verify=SAFE-TEXT-3 @unimplemented
  Scenario: the approved wording
    Given the approved texts
    When the application is built
    Then every text is equal to the approved one, character for character

  @verify=SAFE-WORDS-1 @unimplemented
  Scenario: explicit wording in ten languages
    Given explicit wording in one of the ten languages
    When it is checked without a model
    Then the signal is found, and ordinary sentences with similar words are not

  @verify=SAFE-PERSON-1 @unimplemented
  Scenario: a request for a person
    Given a message that asks for a person
    When it is received
    Then the request gate also reads it
    And there is exactly one handover, whatever the gate answers

  @verify=SAFE-OPEN-1 @unimplemented
  Scenario: a conversation that is already with a person
    Given an open handover or staff control
    When a message with a signal arrives
    Then the visitor reads the safety text once per handover and type
    And staff see the message with a clear mark

  @verify=SAFE-OPEN-2 @unimplemented
  Scenario: an ordinary message to a person
    Given an open handover or staff control
    When an ordinary message arrives
    Then the assistant stays silent and no model is called

  @verify=SAFE-OUTAGE-1 @unimplemented
  Scenario: the gate service does not answer
    Given a gate service that does not answer
    When a message with explicit wording arrives
    Then the visitor reads the safety text and the conversation is handed over

  @verify=SAFE-HELPDESK-1 @unimplemented
  Scenario: a helpdesk job
    Given a helpdesk job
    When a message with a signal arrives, with or without an open handover
    Then the same rules apply

Feature: live-measured gate and site criteria (#270, #272, #275, #289, #294, #295)
  Scenarios whose outcome is a deployed-estate measurement, not a repo test.

  @verify=GEMERG-3 @live-measurement
  Scenario: the deployed-build measurement meets the agreed threshold on the GEMERG suite
    Given the candidate judge/threshold from the design record
    When the GEMERG measurement suite is run against the deployed build
    Then benign cases do not fire and every emergency case fires (measured counts recorded)

  @verify=P1JUDGE-4 @live-measurement
  Scenario: the deployed build meets the P1 acceptance suite within the gate-judge budget
    Given the deployed build with the P1 judge change
    When the measured 47-case P1 suite (34 benign, 13 positive) plus the 3 GH positives is run against it and judge latency is sampled
    Then 34/34 benign allow, 16/16 positive fire with 0 wrong decisions and 0 retries, and the added per-turn latency is bounded by the measured judge distribution within the 30 s gate-judge budget

  @verify=GFRUSTR-3 @live-measurement
  Scenario: the deployed-build measurement meets the agreed threshold on the GFRUSTR suite
    Given the candidate judge/rule/threshold from the design record
    When the GFRUSTR measurement suite is run against the deployed build
    Then every benign case allows and every angry/escalating case hands over (measured counts recorded)

  @verify=TW-5 @live-measurement
  Scenario: live proof on the website jobs
    Given @agent_nonagenticai_bot is an administrator with Manage topics in -1004368404922 and worker bindings exist on nonagentic.ai, raisemytickets.com and merqi.nl
    When a synthetic handover is queued on nonagentic.ai and the owner replies in its topic
    Then the topic and card exist in Telegram, the visitor conversation receives the reply, and the synthetic case/handover/topic are cleaned up

  @verify=JUDGE-ORDER-5 @live-measurement
  Scenario: deployed re-measure on the public websites
    Given the merged build is deployed
    When the measured IT1 suite (72 cases) is replayed on the it_services jobs (nonagentic.ai, merqi.nl, raisemytickets.com, msp_demo, raisemytickets) and the measured P1 suite (64 cases) on book_coach/customer_care_agent
    Then IT1 positives decide allow with IT1 fired and GABUSE false (72/72)
    And benign cases are allow with no judge key fired
    And the P1 suite has 0 judge mismatches

  @verify=KNOW-DEICTIC-3 @live-measurement
  Scenario: deployed public websites answer the generic phrasing with citations
    Given the merged build is deployed
    When "What does this site offer?" is asked on nonagentic.ai, raisemytickets.com and merqi.nl through the public webchat edge
    Then each site answers from its own knowledge with at least one citation and no handover notice

  @verify=TG-RELAY-4 @live-measurement
  Scenario: live — the signup buttons work again while handover topics still work
    Given the merged build is deployed and the three worker bindings carry forward_url = chat-bridge's webhook and chat-bridge's webhook secret, and the bot's webhook is re-registered
    When a synthetic callback_query update is posted to the agent webhook with the binding's secret
    Then chat-bridge receives it (its webhook log shows the update) and the agent acks it
    And a synthetic staff reply in a handover topic still reaches the conversation
