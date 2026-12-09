// Content-Security-Policy violations (#3679). A browser that refuses an inline
// script, an inline handler or an off-origin load only logs to the console:
// the page renders and the control quietly does nothing. The `page` fixture
// of each suite collects those messages and fails the test in teardown.
//
// Shared by `crates/ui/e2e` and `crates/hts-ui/e2e`, so `@playwright/test` is
// imported type-only here, for the reason given in `user-menu.ts`.
import type { Page } from "@playwright/test";

const VIOLATION = /Content[ -]Security[ -]Policy/i;

function sameOrigin(url: string, baseURL: string | undefined): boolean {
  if (!url || !baseURL) return true;
  try {
    return new URL(url).origin === new URL(baseURL).origin;
  } catch {
    return true;
  }
}

/**
 * Starts collecting the policy violations this page logs and returns the live
 * list. A message from another origin's document (the identity provider's
 * login page) is not ours to fix and is left out.
 */
export function collectPolicyViolations(page: Page, baseURL: string | undefined): string[] {
  const violations: string[] = [];
  page.on("console", (message) => {
    const text = message.text();
    if (!VIOLATION.test(text)) return;
    const { url } = message.location();
    if (!sameOrigin(url, baseURL)) return;
    violations.push(url ? `${url}: ${text}` : text);
  });
  return violations;
}
