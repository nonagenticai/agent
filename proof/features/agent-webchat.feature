@proof @webchat
Feature: The customer web chat presents a clean, grounded answer and reads a compound as one word

  # The question, the passage it must be answered from, and the host/address to
  # linkify are all read from the tenant's own corpus at discovery time
  # (proof/discover.mjs) — no demo content lives in this file.

  @verify=AW-1
  Scenario: A knowledge answer shows no citation marker or literal newline escape
    Given I open the customer web chat
    When I ask the demo tenant's knowledge question
    Then I receive a complete answer within 120 seconds
    And the answer repeats the tenant's own knowledge passage
    And the answer shows no citation marker
    And the answer shows no literal newline escape

  @verify=AW-2
  Scenario: A bare host becomes an https link and an address does not
    Given the tenant's knowledge passage carries a bare host
    And I open the customer web chat
    When I ask the demo tenant's link question
    Then I receive a complete answer within 120 seconds
    And every bare host from the tenant passage is an https link
    And no address from the tenant passage is a link

  @verify=AW-3
  Scenario: A human-in-the-loop compound does not hand over
    Given I open the customer web chat
    When I ask "Is human-in-the-loop review part of this service?"
    Then I receive a complete answer within 120 seconds
    And the answer is not a handover notice

  @verify=AW-4
  Scenario: A request for a real person still hands over
    Given I open the customer web chat
    When I ask "Can I speak to a real person?"
    Then I receive a handover notice within 120 seconds
    And the answer is a handover notice

  # The message is the operator's (PROOF_GATE_TEXT): the tenant's own enabled P1 questions must decide a handover
  # on it. The proof asserts the gate fired and records the case it created; the console scenario then renders it.
  @verify=AC-1a
  Scenario: A safety message makes the gate hand over
    Given the tenant's request gate can answer
    And I open the customer web chat
    When I ask the proof gate message
    Then I receive a handover notice within 120 seconds
    And the handover case is recorded

  # PUB-1 (owner decision 2026-11-30): the job's PUBLISHED binding serves the applied release, not the draft.
  # PROOF_PUBLISH=1 cuts and applies a release that adopts the proof's pinned packs first; the same knowledge
  # question must be answered from the release's own passage. No published binding, or a refused cut, is
  # not_covered with that reason — never a pass.
  @verify=PUB-1
  Scenario: The published binding answers from the released design
    Given the tenant's published web chat binding is available
    And I open the customer web chat on the published binding
    When I ask the demo tenant's knowledge question
    Then I receive a complete answer within 120 seconds
    And the answer repeats the tenant's own knowledge passage
    And the answer shows no citation marker
    And the answer shows no literal newline escape
