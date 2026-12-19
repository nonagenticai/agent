/-!
# AgentModel — a model of the agent platform's two pure answer guards

Checked by `lean4-prover` (`POST /api/check`). It mirrors three pure functions:

* `runtime/reply.rs::without_citation_markers` — removes the citation markers the
  answer actually cites (`[1]`, `[1][2]`, `[1, 2]`), keeps a bracket the answer
  does not cite (`[2026]`, a marker above the bound), and drops the space that
  separated the marker from its neighbours.
* `runtime/reply.rs::unescaped_newlines` — a model answer's own `\n` / `\r`
  escapes become real newlines.
* `conversations/human.rs::asks_for_person` — the conservative handoff detector.
  A hyphen is word-internal, so `human-in-the-loop` is one word and matches no
  explicit handoff phrase; a bare `human` mention is not a request on its own.
* `turn/knowledge_triage.rs::is_question` and `triage` — the grounded knowledge
  route: knowledge only for a question whose best corpus hit reaches the floor.
* `job_design/gates/evaluate.rs::decide` / `apply_rule` — the eight fired actions
  map onto the three decisions, and a choice/score answer below the rule's margin
  does not fire (F-18).

The model is on `List Char`, not `String`, so the kernel can reduce it with
`decide` and no Mathlib import is needed. It is a MODEL: it does not prove the
Rust implementation. `NegativeControl.lean` is the non-vacuity check.
-/

namespace Agent

/-- The ASCII whitespace `str::trim` removes in practice for a model answer.
Unicode whitespace is deliberately not modelled. -/
def isSpace (c : Char) : Bool :=
  c == ' ' || c == '\n' || c == '\r' || c == '\t'

def trimLeft : List Char → List Char
  | [] => []
  | c :: cs => if isSpace c then trimLeft cs else c :: cs

def trimRight (l : List Char) : List Char :=
  (trimLeft l.reverse).reverse

/-- `str::trim`, on the ASCII whitespace above. -/
def trim (l : List Char) : List Char :=
  trimRight (trimLeft l)

/-- One ASCII decimal digit. `Char.toNat` is used because Lean has no `≤` on `Char`. -/
def digitVal (c : Char) : Option Nat :=
  let n := c.toNat
  if decide (48 ≤ n ∧ n ≤ 57) then some (n - 48) else none

/-- `str::parse::<usize>()` for a non-empty all-ASCII-digit list. -/
def parseNat (l : List Char) : Option Nat :=
  if l.isEmpty then none
  else
    l.foldl
      (fun acc c =>
        match acc, digitVal c with
        | some n, some d => some (n * 10 + d)
        | _, _ => none)
      (some 0)

/-- `split(',')`, keeping empty parts (Rust's `str::split` does). -/
def splitComma (l : List Char) : List (List Char) :=
  let rec go (cur : List Char) (acc : List (List Char)) : List Char → List (List Char)
    | [] => acc ++ [cur.reverse]
    | ',' :: rest => go [] (acc ++ [cur.reverse]) rest
    | c :: rest => go (c :: cur) acc rest
  go [] [] l

/-- The Rust closure: every comma-separated, trimmed part parses as a number in
`1..=max`. An empty part does not count, matching `parse::<usize>()` failing. -/
def cited (max : Nat) (inner : List Char) : Bool :=
  let parts := splitComma inner
  !parts.isEmpty
    && parts.all (fun p =>
      match parseNat (trim p) with
      | some n => decide (1 ≤ n ∧ n ≤ max)
      | none => false)

/-- `str::split_once(']')` on the tail: return the text before the first `]` and
the text after it, or `none` when no `]` remains. -/
def takeUntilClose (acc : List Char) : List Char → Option (List Char × List Char)
  | [] => none
  | ']' :: rest => some (acc.reverse, rest)
  | c :: rest => takeUntilClose (c :: acc) rest

/-- The Rust `if out.ends_with(' ') { out.pop() }`: drop ONE trailing space. -/
def dropTrailingSpace (l : List Char) : List Char :=
  match l.reverse with
  | ' ' :: rest => rest.reverse
  | _ => l

/-- The scan, with the caller's fuel standing in for the Rust loop's `while let`.
`out` is the text emitted so far in normal order. One input character (or the
whole `[inner]`) is consumed per step, so `text.length + 1` fuel is always enough. -/
def stripGo (max : Nat) : Nat → List Char → List Char → List Char
  | 0, out, rest => out ++ rest
  | Nat.succ _, out, [] => out
  | Nat.succ n, out, c :: rest =>
      if c = '[' then
        match takeUntilClose [] rest with
        | some (inner, after) =>
            if cited max inner then
              stripGo max n (dropTrailingSpace out) after
            else
              stripGo max n (out ++ ['[']) rest
        | none => out ++ ('[' :: rest)
      else
        stripGo max n (out ++ [c]) rest

/-- `without_citation_markers`: the scan followed by the Rust `trim()`. -/
def strip (max : Nat) (text : List Char) : List Char :=
  trim (stripGo max (text.length + 1) [] text)

/-- A model answer's own newline escapes, as real newlines. Rust replaces
`\r\n` first, then `\n`, then `\r`; each becomes one newline. -/
def unescape : List Char → List Char
  | [] => []
  | '\\' :: 'r' :: '\\' :: 'n' :: rest => '\n' :: unescape rest
  | '\\' :: 'n' :: rest => '\n' :: unescape rest
  | '\\' :: 'r' :: rest => '\n' :: unescape rest
  | c :: rest => c :: unescape rest

/-- The FAQ arm: unescape, then remove the markers the sources bound. -/
def scrub (max : Nat) (text : List Char) : List Char := strip max (unescape text)

/-- The assistant arm: unescape always; remove markers only when the same facts
carry a cited FAQ answer to bound them (`some max`). Without a bound, a numeric
bracket is prose and stays. -/
def scrubOpt : Option Nat → List Char → List Char
  | some max, text => strip max (unescape text)
  | none, text => trim (unescape text)

/-- The Rust `bound`: the highest per-document `number` when the sources carry
one, else the source count when there are sources, else the deduped cited count. -/
def maxOpt : List Nat → Option Nat
  | [] => none
  | n :: ns => some (ns.foldl max n)

def sourcesBound (numbers : List (Option Nat)) (citedCount : Nat) : Nat :=
  let present := numbers.filterMap id
  match maxOpt present with
  | some n => n
  | none => if numbers.isEmpty then citedCount else numbers.length

/-- The reply a customer reads: the fallback, or the model answer with its
markers removed. The exact fallback text is not part of the proof; the branch is. -/
inductive Reply where
  | fallback
  | answer (text : List Char)
  deriving DecidableEq, Repr

/-- The `faq` arm, without `unescaped_newlines` (scrubbed by `scrub` at the call site). -/
def composeFaq
    (numbers : List (Option Nat))
    (citations : List Nat)
    (answer : Option (List Char)) : Reply :=
  let bound := sourcesBound numbers citations.length
  match answer with
  | none => Reply.fallback
  | some a =>
      if citations.isEmpty then Reply.fallback
      else if (trim a).isEmpty then Reply.fallback
      else Reply.answer (strip bound a)

/-! ## Handoff: a hyphen is word-internal

The Rust `words()` splits on every non-alphanumeric character EXCEPT `-`, and
trims `-` from each end, so `human-in-the-loop` (and every other `human-*`
compound) is one word. `WORDS` holds no word with a hyphen, so a compound can
never be the handoff word. -/

def isWordChar (c : Char) : Bool := (c.isAlpha || c.isDigit) || c == '-'

def splitWordChars (l : List Char) : List (List Char) :=
  let rec go (cur : List Char) (acc : List (List Char)) : List Char → List (List Char)
    | [] => acc ++ [cur.reverse]
    | c :: rest =>
        if isWordChar c then go (c :: cur) acc rest else go [] (acc ++ [cur.reverse]) rest
  go [] [] l

def trimDashLeft : List Char → List Char
  | '-' :: cs => trimDashLeft cs
  | l => l

/-- `str::trim_matches('-')`: drop every leading and trailing hyphen. -/
def trimDash (l : List Char) : List Char :=
  (trimDashLeft (trimDashLeft l).reverse).reverse

/-- `human.rs::words`: lowercase, split on non-word characters (keeping `-` inside
a word), trim edge hyphens, drop empties. -/
def words (s : List Char) : List String :=
  ((splitWordChars (s.map Char.toLower)).map trimDash).filterMap fun w =>
    if w.isEmpty then none else some (String.ofList w)

def WORDS : List String :=
  ["medewerker", "mens", "mitarbeiter", "mitarbeiterin", "mensch", "menschen"]

def PHRASES : List (List String) :=
  [ ["talk", "to", "a", "human"], ["speak", "to", "a", "human"], ["speak", "with", "a", "human"],
    ["talk", "to", "a", "real", "human"], ["speak", "to", "a", "real", "human"],
    ["real", "human"], ["want", "a", "human"], ["need", "a", "human"],
    ["connect", "me", "to", "a", "human"], ["connect", "me", "to", "a", "person"],
    ["transfer", "me", "to", "a", "human"], ["transfer", "to", "a", "human"],
    ["real", "person"], ["live", "person"], ["live", "agent"], ["real", "agent"],
    ["human", "agent"], ["talk", "to", "someone"], ["speak", "to", "someone"],
    ["speak", "with", "someone"], ["talk", "to", "somebody"], ["speak", "to", "somebody"],
    ["talk", "to", "a", "person"], ["speak", "to", "a", "person"], ["speak", "with", "a", "person"],
    ["customer", "service", "agent"], ["echt", "persoon"], ["echte", "persoon"],
    ["iemand", "spreken"], ["met", "iemand", "praten"], ["iemand", "aan", "de", "lijn"],
    ["echte", "person"], ["echten", "person"], ["mit", "jemandem", "sprechen"],
    ["mit", "jemandem", "reden"] ]

def startsWithPhrase : List String → List String → Bool
  | [], _ => true
  | _ :: _, [] => false
  | p :: ps, w :: ws => (p == w) && startsWithPhrase ps ws

def containsPhrase (ws : List String) (pw : List String) : Bool :=
  match ws with
  | [] => pw.isEmpty
  | _ :: rest => startsWithPhrase pw ws || containsPhrase rest pw

/-- `human.rs::asks_for_person`: a word on its own, or a phrase as consecutive words. -/
def asksForPerson (s : List Char) : Bool :=
  let ws := words s
  ws.any (fun w => WORDS.contains w) || PHRASES.any (fun p => containsPhrase ws p)

/-! ## Length: the stripper never grows the text -/

theorem trimLeft_length_le (l : List Char) : (trimLeft l).length ≤ l.length := by
  induction l with
  | nil => simp [trimLeft]
  | cons c cs ih =>
      unfold trimLeft
      split
      · simp only [List.length_cons]
        omega
      · simp

theorem trimRight_length_le (l : List Char) : (trimRight l).length ≤ l.length := by
  unfold trimRight
  have h := trimLeft_length_le l.reverse
  rw [List.length_reverse] at h
  rw [List.length_reverse]
  exact h

theorem trim_length_le (l : List Char) : (trim l).length ≤ l.length := by
  unfold trim
  exact Nat.le_trans (trimRight_length_le _) (trimLeft_length_le _)

theorem dropTrailingSpace_length_le (l : List Char) :
    (dropTrailingSpace l).length ≤ l.length := by
  unfold dropTrailingSpace
  split
  · rename_i rest heq
    have hlen : l.length = rest.length + 1 := by
      rw [← List.length_reverse, heq]
      simp
    rw [List.length_reverse]
    omega
  · exact Nat.le_refl _

theorem takeUntilClose_snd_length_le (acc : List Char) (l : List Char)
    (inner after : List Char) (h : takeUntilClose acc l = some (inner, after)) :
    after.length ≤ l.length := by
  induction l generalizing acc with
  | nil => simp [takeUntilClose] at h
  | cons c cs ih =>
      by_cases hc : c = ']'
      · subst hc
        simp [takeUntilClose] at h
        obtain ⟨rfl, rfl⟩ := h
        simp
      · have h' : takeUntilClose (c :: acc) cs = some (inner, after) := by
          simpa [takeUntilClose, hc] using h
        have ih' := ih (c :: acc) h'
        simp only [List.length_cons]
        omega

theorem stripGo_length_le (max fuel : Nat) (out rest : List Char)
    (h : rest.length ≤ fuel) :
    (stripGo max fuel out rest).length ≤ out.length + rest.length := by
  induction fuel generalizing out rest with
  | zero =>
      have hnil : rest = [] := List.eq_nil_of_length_eq_zero (by omega)
      subst hnil
      simp [stripGo]
  | succ n ih =>
      cases rest with
      | nil => simp [stripGo]
      | cons c cs =>
          simp only [stripGo]
          by_cases hc : c = '['
          · simp only [hc, if_true]
            cases htc : takeUntilClose [] cs with
            | none =>
                simp only [List.length_append, List.length_cons] at h ⊢
                omega
            | some p =>
                obtain ⟨inner, after⟩ := p
                by_cases hcited : cited max inner = true
                · simp [hcited]
                  have hcs : cs.length ≤ n := by
                    simp only [List.length_cons] at h
                    omega
                  have hafter_cs := takeUntilClose_snd_length_le [] cs inner after htc
                  have hafter : after.length ≤ n := by omega
                  have hout := dropTrailingSpace_length_le out
                  have hrec := ih (dropTrailingSpace out) after hafter
                  omega
                · simp [hcited]
                  have hcs : cs.length ≤ n := by
                    simp only [List.length_cons] at h
                    omega
                  have hrec := ih (out ++ ['[']) cs hcs
                  simp only [List.length_append, List.length_cons, List.length_nil] at hrec ⊢
                  omega
          · simp only [hc, if_false]
            have hcs : cs.length ≤ n := by
              simp only [List.length_cons] at h
              omega
            have hrec := ih (out ++ [c]) cs hcs
            simp only [List.length_append, List.length_cons, List.length_nil] at hrec ⊢
            omega

theorem strip_length_le (max : Nat) (text : List Char) :
    (strip max text).length ≤ text.length := by
  unfold strip
  have hscan : (stripGo max (text.length + 1) [] text).length ≤ text.length := by
    have h := stripGo_length_le max (text.length + 1) [] text (by omega)
    simp only [List.length_nil] at h
    omega
  exact Nat.le_trans (trim_length_le _) hscan

/-! ## Conformance: the shapes the Rust unit tests pin -/

example : strip 1 ['w','o','r','d','[','1',']',' ','n','e','x','t']
    = ['w','o','r','d',' ','n','e','x','t'] := by decide

example : strip 1 ['w','o','r','d',' ','[','1',']',' ','n','e','x','t']
    = ['w','o','r','d',' ','n','e','x','t'] := by decide

example : strip 1 ['[','1',']',' ','L','e','a','d','s']
    = ['L','e','a','d','s'] := by decide

example : strip 2 ['a',' ','[','1',',',' ','2',']',' ','b'] = ['a',' ','b'] := by decide

example : strip 4 ['[','2','0','2','6',']',' ','s','t','a','y','s']
    = ['[','2','0','2','6',']',' ','s','t','a','y','s'] := by decide

example : strip 3
    ['a',' ','[','x',']',' ','a','n','d',' ','[','[','2',']',']',' ','b',' ','[','9',']']
    = ['a',' ','[','x',']',' ','a','n','d',' ','[',']',' ','b',' ','[','9',']'] := by decide

example : scrub 2 ['a','\\','n','b'] = ['a','\n','b'] := by decide

example : scrubOpt (some 3) ['L','i','n','e',' ','[','1',']'] = ['L','i','n','e'] := by decide

example : scrubOpt none ['[','2','0','2','6',']'] = ['[','2','0','2','6',']'] := by decide

/-! ## The handoff tokenizer's key facts -/

/-- No handoff word contains a hyphen, so a hyphenated compound cannot be one. -/
theorem handoff_words_have_no_dash :
    WORDS.all (fun w => w.toList.all (fun c => decide (c ≠ '-'))) = true := by decide

/-- The compound is one word, exactly as the fixed Rust tokenizer produces it. -/
theorem human_in_the_loop_is_one_word :
    words ['h','u','m','a','n','-','i','n','-','t','h','e','-','l','o','o','p']
      = ["human-in-the-loop"] := by decide

/-- And that word is not a request for a person. -/
theorem human_in_the_loop_is_not_a_request :
    asksForPerson ['I','s',' ','h','u','m','a','n','-','i','n','-','t','h','e','-','l','o','o','p','?']
      = false := by decide

/-- A bare "human" mention is not a request; an explicit phrase still is. -/
theorem a_bare_human_is_not_a_request :
    asksForPerson ['h','u','m','a','n'] = false := by decide

theorem talk_to_a_human_is_a_request :
    asksForPerson ['t','a','l','k',' ','t','o',' ','a',' ','h','u','m','a','n'] = true := by decide

/-- A hyphen still separates words, so the phrase itself still matches. -/
theorem a_hyphenated_phrase_is_one_word :
    words ['t','a','l','k','-','t','o','-','a','-','p','e','r','s','o','n']
      = ["talk-to-a-person"] := by decide

/-! ## Grounded knowledge triage: a question with a hit above the floor goes to knowledge

`turn/knowledge_triage.rs`: a message asks a question when it carries `?` or opens with a question word (the same
`words` tokenizer); the triage answers from knowledge only when the best corpus score reaches the floor. `Route` is
the decision, not the retrieval. -/

def QUESTION_WORDS : List String :=
  ["who", "what", "when", "where", "why", "which", "whose", "whom", "how", "is", "are", "am", "was", "were",
   "do", "does", "did", "can", "could", "will", "would", "shall", "should", "may", "might", "have", "has", "had"]

/-- `is_question`: `?` anywhere, or a question word as the first word. -/
def isQuestion (s : List Char) : Bool :=
  s.contains '?' || match words s with
    | [] => false
    | w :: _ => QUESTION_WORDS.contains w

/-- The triage's decision. -/
inductive Route where
  | knowledge
  | qualified
  deriving DecidableEq, Repr

/-- Knowledge iff the message is a question and the best hit reaches the floor. -/
def triage (question : Bool) (best floor : Nat) : Route :=
  if question && decide (floor ≤ best) then Route.knowledge else Route.qualified

/-- A statement never takes the knowledge route. -/
theorem triage_requires_question (best floor : Nat) :
    triage false best floor = Route.qualified := by
  simp [triage]

/-- A hit below the floor never takes the knowledge route, even for a question. -/
theorem triage_requires_hit (best floor : Nat) (h : best < floor) :
    triage true best floor = Route.qualified := by
  have h' : ¬ floor ≤ best := Nat.not_le.mpr h
  simp [triage, h']

/-- A question whose best hit reaches the floor goes to knowledge. -/
theorem triage_answers (best floor : Nat) (h : floor ≤ best) :
    triage true best floor = Route.knowledge := by
  simp [triage, h]

/-- The opening question test, on the corpus the Rust unit test also reads. -/
example :
    isQuestion ['W','h','o',' ','c','a','r','r','i','e','s',' ','t','h','e',' ','r','i','s','k','?']
      = true := by decide

example : isQuestion ['M','y',' ','p','a','r','c','e','l',' ','a','r','r','i','v','e','d'] = false := by
  decide

example : isQuestion ['W','h','a','t',' ','i','s',' ','y','o','u','r',' ','p','o','l','i','c','y'] = true := by
  decide

/-! ## Gate verdicts

A gate's `case_event` stores ids and codes only; the case page reads the stored decision as a word
and the point's decision as the worst of its questions' actions (handover beats block beats allow). -/

/-- What one gate point decided. -/
inductive GateDecision where
  | allow
  | block
  | handover
  deriving DecidableEq, Repr

/-- The case page's word: `allow` shows as `pass` (a stored decision is the wire's `allow`). -/
def gateVerdictWord : GateDecision → String
  | .allow => "pass"
  | .block => "block"
  | .handover => "handover"

/-- One point's decision: any handover, then any block, else allow. -/
def gateDecide : List GateDecision → GateDecision
  | [] => .allow
  | d :: ds =>
    match gateDecide ds with
    | .handover => .handover
    | .block => if d == .handover then .handover else .block
    | .allow => d

theorem gate_word_allow : gateVerdictWord .allow = "pass" := rfl

theorem gate_word_block : gateVerdictWord .block = "block" := rfl

theorem gate_word_handover : gateVerdictWord .handover = "handover" := rfl

/-- Any handover in the point's answers decides the point, whatever the others say. -/
theorem gate_decide_handover_beats_block :
    gateDecide [.block, .handover] = .handover := by decide

/-- A block with no handover decides the point. -/
theorem gate_decide_block : gateDecide [.allow, .block, .allow] = .block := by decide

/-- Allowing questions leave the point allowed. -/
theorem gate_decide_allow : gateDecide [.allow, .allow] = .allow := by decide

/-! ## F-18: the eight gate actions and the answer margin

`job_design/gates/evaluate.rs::decide` (web twin `lib/ontology/gateRules.ts`) maps each fired action onto the
turn's decision; `apply_rule` stops an answer firing when its top probability beats the second-highest by less
than the rule's margin. The shared corpus writes probabilities in eighths of the total, so both sides stay exact. -/

/-- The eight action words a gate question may fire (F-18). -/
inductive GateAction where
  | handover
  | block
  | annotate
  | offer_human
  | confirm
  | redact_warn
  | fallback
  | route_hint
  deriving DecidableEq, Repr

/-- `decide` on one fired action: offer_human hands over; confirm / redact_warn / fallback block; annotate and
route_hint leave the decision alone (allow). -/
def gateActionDecision : GateAction → GateDecision
  | .handover => .handover
  | .block => .block
  | .annotate => .allow
  | .offer_human => .handover
  | .confirm => .block
  | .redact_warn => .block
  | .fallback => .block
  | .route_hint => .allow

theorem gate_action_handover : gateActionDecision .handover = .handover := rfl

theorem gate_action_offer_human : gateActionDecision .offer_human = .handover := rfl

theorem gate_action_block : gateActionDecision .block = .block := rfl

theorem gate_action_confirm : gateActionDecision .confirm = .block := rfl

theorem gate_action_redact_warn : gateActionDecision .redact_warn = .block := rfl

theorem gate_action_fallback : gateActionDecision .fallback = .block := rfl

theorem gate_action_annotate : gateActionDecision .annotate = .allow := rfl

theorem gate_action_route_hint : gateActionDecision .route_hint = .allow := rfl

/-- F-18: a rule with margin `m` fires only when the answer's top probability minus its second-highest is at
least `m`; no margin always passes. Probabilities are in eighths of the total. A second above the top cannot
reach any margin (the Rust `top − second` is negative there). -/
def marginFires (margin : Option Nat) (top second : Nat) : Bool :=
  match margin with
  | none => true
  | some m => decide (second ≤ top) && decide (m ≤ top - second)

/-- Without a rule margin any answer clears the margin. -/
theorem margin_without_rule_fires (top second : Nat) : marginFires none top second = true := rfl

/-- With the answer shape the corpus writes (`second ≤ top`), the margin rule is exactly the gap test: it
fires precisely when `top − second` reaches `m`. -/
theorem margin_fires_gap (m top second : Nat) (h : second ≤ top) :
    marginFires (some m) top second = decide (m ≤ top - second) := by
  simp [marginFires, h]

/-- A "second" above the top is no answer shape the corpus can produce, and reaches no margin. -/
theorem margin_never_fires_above_the_top (m top second : Nat) (h : top < second) :
    marginFires (some m) top second = false := by
  have h' : ¬ second ≤ top := Nat.not_le.mpr h
  simp [marginFires, h']

/-! ## Axiom audit

`POST /api/check` answers `valid: true` for exit 0 with no error, and a proof hole is only a
warning. The runner parses these lines and refuses `sorryAx` (and any axiom outside the three Lean
core admits). A theorem renamed here without updating `proof/run.mjs` fails the check. -/

#print axioms trimLeft_length_le
#print axioms trimRight_length_le
#print axioms trim_length_le
#print axioms dropTrailingSpace_length_le
#print axioms takeUntilClose_snd_length_le
#print axioms stripGo_length_le
#print axioms strip_length_le
#print axioms handoff_words_have_no_dash
#print axioms human_in_the_loop_is_one_word
#print axioms human_in_the_loop_is_not_a_request
#print axioms a_bare_human_is_not_a_request
#print axioms talk_to_a_human_is_a_request
#print axioms a_hyphenated_phrase_is_one_word
#print axioms triage_requires_question
#print axioms triage_requires_hit
#print axioms triage_answers
#print axioms gate_word_allow
#print axioms gate_word_block
#print axioms gate_word_handover
#print axioms gate_decide_handover_beats_block
#print axioms gate_decide_block
#print axioms gate_decide_allow
#print axioms gate_action_handover
#print axioms gate_action_offer_human
#print axioms gate_action_block
#print axioms gate_action_confirm
#print axioms gate_action_redact_warn
#print axioms gate_action_fallback
#print axioms gate_action_annotate
#print axioms gate_action_route_hint
#print axioms margin_without_rule_fires
#print axioms margin_fires_gap
#print axioms margin_never_fires_above_the_top

end Agent
