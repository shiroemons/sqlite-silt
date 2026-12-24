// What every JavaScript package has to refuse, with the cases that the other languages share.
import assert from "node:assert/strict";
import fs from "node:fs";

const cases = JSON.parse(fs.readFileSync(new URL("./policy.json", import.meta.url), "utf8"));

export const { policy, refused_policy_texts: refusedPolicyTexts } = cases;

/** Policies that JavaScript code could pass by mistake, and that would not limit anything as JSON. */
const mistakes = [
  undefined,
  null,
  "",
  [],
  JSON.stringify(policy),
  Promise.resolve(policy),
  { ...policy, allowed_attributes: undefined },
  { allowed_attributes: ["title", undefined] },
  { max_limit: undefined },
];

function assertRefuses(name, call, reason) {
  assert.throws(call, (err) => {
    assert.ok(String(err?.message ?? err).includes(reason), `${name}: ${err}`);
    return true;
  }, name);
}

/**
 * Checks functions that search with `(query, policy)`, or describe an index with `(policy)`.
 *
 * @param {Record<string, (query: any, policy: any) => unknown>} searches
 * @param {Record<string, (policy: any) => unknown>} infos
 */
export function checkPolicyIsEnforced(searches, infos = {}) {
  const calls = { ...infos };
  for (const [name, search] of Object.entries(searches)) {
    for (const { query, reason } of cases.refused_queries) {
      assertRefuses(`${name} ${JSON.stringify(query)}`, () => search(query, policy), reason);
    }
    assert.doesNotThrow(() => search({ q: "mug" }, policy), name);
    calls[name] = (value) => search({ q: "mug" }, value);
  }
  for (const [name, call] of Object.entries(calls)) {
    for (const { policy, reason } of cases.refused_policies) {
      assertRefuses(`${name} ${JSON.stringify(policy)}`, () => call(policy), reason);
    }
    for (const [i, mistake] of mistakes.entries()) {
      assert.throws(() => call(mistake), TypeError, `${name} with mistake ${i}`);
    }
  }
}
