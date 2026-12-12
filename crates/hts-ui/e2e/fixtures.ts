// Specs import { test, expect } from here, not from @playwright/test, so every
// test fails when its page logs a Content-Security-Policy violation (#3679).
// The browser only logs a violation; the blocked control would otherwise
// quietly do nothing.
import { test as base, expect } from "@playwright/test";
import { collectPolicyViolations } from "../../ui/e2e/pages/csp";

export const test = base.extend({
  page: async ({ page, baseURL }, use) => {
    const policyViolations = collectPolicyViolations(page, baseURL);

    await use(page);

    expect(
      policyViolations,
      "the page logged Content-Security-Policy violations (#3679)",
    ).toEqual([]);
  },
});

export { expect };
