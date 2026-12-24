import test from "node:test";
import assert from "node:assert/strict";
import { redactBody } from "./redact.ts";

test("redacts a secret form parameter and leaves others", () => {
    assert.equal(redactBody("code=abc123&keep=yes"), "code=(redacted)&keep=yes");
    assert.equal(
        redactBody("access_token=tok-123&page=2&limit=10"),
        "access_token=(redacted)&page=2&limit=10",
    );
});

test("non-form bodies still go through text redaction", () => {
    assert.equal(redactBody("plain text"), "plain text");
    assert.equal(redactBody("{not json"), "{not json");
    const jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.signature";
    assert.equal(redactBody(jwt), `${jwt.slice(0, 8)}…(redacted)`);
});

test("a long failing form candidate is checked in linear time", () => {
    // The old regex (`A+=[^\s]*(&A+=[^\s]*)*`) backtracked exponentially on this shape.
    const adversarial = "%=&%=".repeat(20000) + " x";
    const started = Date.now();
    const out = redactBody(adversarial);
    const elapsed = Date.now() - started;
    assert.equal(typeof out, "string");
    assert.ok(elapsed < 2000, `took ${elapsed}ms`);
});
