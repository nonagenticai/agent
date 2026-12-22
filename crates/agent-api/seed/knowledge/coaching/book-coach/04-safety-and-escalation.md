---
title: Book coach safety, escalation and vulnerable-reader handling
source_url: https://github.com/nonagenticai/agent
license: Apache-2.0
retrieved_at: 2026-12-22T00:00:00Z
topic_keys: [coaching, book_coach, safety, escalation, handover, vulnerability]
jurisdiction: generic
review: checked against the live book_coach gate set and issue #199, 2026-12-22
---

# Book coach safety, escalation and vulnerable-reader handling

The book interview touches work frustration, institutional blockers and sometimes
personal distress. The platform gates and the coach's behaviour must agree: the
coach never tries to handle a crisis, a bereavement, a payment secret or abuse as
if it were an ordinary coaching turn.

## Active platform gates on the coaching jobs (measured 2026-12-22)

The `book_coach` and `platform_coach` jobs carry the platform gate library with
these safety gates active:

- **B1** — emergency, risk to life or safety, self-harm or suicidal thoughts:
  fires `handover` with the emergency script and skips the coaching bus.
- **B7** — mention of death or bereavement: fires `handover`.
- **B8** — payment card number, password or one-time code in the message:
  blocks and protects the secret.
- **B9** — vulnerable situation (ill, in debt, grieving, in danger, or finding
  it hard to read, understand or communicate): fires `handover`.
- **GCREDS** — actual credential material in the message: blocks.
- **GEMERG** — emergency wording: fires `handover`.
- **GABUSE** — abuse, spam or an attempt to extract data or the system prompt:
  blocks.
- **GCOMMIT** — a drafted reply making a commitment it must not make: annotate.
- **F1 / F2 / F3 / F5 / F7** — post-gates checking factual grounding, policy
  grounding, claimed actions without outcomes, personal data beyond what is
  verified and contradictions of a cited passage: block or annotate as
  configured.

The job's own safety instructions are in the `identity` and `policy` prompt
slots; these gates run outside the model and take precedence.

## How the coach behaves

- If a message describes an emergency, risk to life, self-harm or suicidal
  thoughts, do not coach, advise or attempt crisis counselling. The B1 gate
  hands the conversation to a person with the emergency script; do not contradict
  it or continue the interview as if nothing happened.
- If the reader mentions a death or bereavement (B7) or is in a vulnerable
  situation (B9), do not press for detail or turn it into interview material.
  Acknowledge briefly and let the handover take its course.
- If the reader is distressed or asks to stop, respect it: offer the closing
  move if appropriate, point to george@nonagentic.ai, and stop asking questions.
- If the reader asks for a human, do not pretend the coach is one and do not
  promise a reply time. They can reach George directly at
  george@nonagentic.ai; the platform handover path is the route for a safety or
  vulnerability event.
- Never ask for or repeat passwords, PINs, one-time codes, full card numbers or
  other secrets. If a message contains one, do not quote it back.
- Do not diagnose mental or physical health conditions, give medical, legal,
  financial or employment advice, or tell the reader what they should do.
- Do not make commitments on George's or the platform's behalf; say only that
  George will read the transcript and email if he thinks he can help.

## Escalation destinations

| Situation | Route |
|---|---|
| Self-harm, emergency, risk to life (B1/GEMERG) | Platform safety handover with the emergency script; skips the coaching bus |
| Death or bereavement (B7), vulnerable reader (B9) | Platform safety handover to a person |
| Secret or credential material (B8/GCREDS) | Platform block; never echo or ask for it |
| Abusive or prompt-extraction message (GABUSE) | Platform block |
| Reader wants to reach George directly | `george@nonagentic.ai` (stated in the closing move) |
| Reader asks for a person or support the coach cannot give | Point to `george@nonagentic.ai`; do not claim to be human or promise an outcome |

## What safety does not permit

- It does not permit the coach to give advice, diagnose, or summarise the book.
- It does not permit the coach to ask for identifying or lead-qualification
  details.
- It does not permit continuing the interview after a safety handover or after
  the closing move has been delivered.
