import { test, expect, acceptConfirm } from "../pages/fixtures";
import { createResource, deleteResources, waitSearchable } from "../pages/api";
import type { Locator, Page } from "@playwright/test";
import type { ResourcesPage } from "../pages/resources";
import type { TenantsPage } from "../pages/tenants";

// #3765: the rows of a result list come from a FHIR search the page makes
// from script. The tenant travels in a request header, so the browser's HTTP
// cache stores the response under the URL alone and could answer a Back
// navigation with rows read before a delete, or read for another tenant.
// These tests go Back and assert the rows are the server's current ones, and
// that no read a script made after Back was answered from the disk cache
// (#3886): the rows alone do not show it, because whether Chromium reuses a
// stored response depends on when the script asks.

const FHIR_JSON = "application/fhir+json";

// Unique per run, so a re-run against a long-lived server provisions a fresh
// tenant and searches for names no earlier run left behind.
const RUN = Date.now().toString(36);
const EXTRA_TENANT = `back-3765-${RUN}`;

function deepLink(family: string): string {
  return "/ui/resources?url=" + encodeURIComponent(`/Patient?family=${family}`);
}

function row(resources: ResourcesPage, id: string): Locator {
  return resources.results.rows.locator(`[data-resource-id="${id}"]`);
}

// Records every `fetch` the page's scripts make and whether its response
// came from the disk cache. Chromium only (CDP), like the suite.
async function recordScriptReads(page: Page): Promise<{ cached: () => string[]; count: () => number }> {
  const cdp = await page.context().newCDPSession(page);
  await cdp.send("Network.enable");
  const fetches = new Map<string, string>();
  const cached: string[] = [];
  cdp.on("Network.requestWillBeSent", (event) => {
    if (event.type === "Fetch") fetches.set(event.requestId, event.request.url);
  });
  cdp.on("Network.responseReceived", (event) => {
    const url = fetches.get(event.requestId);
    if (url !== undefined && event.response.fromDiskCache) cached.push(url);
  });
  return { cached: () => cached, count: () => fetches.size };
}

// Back to the result list, then: no script read came from the disk cache.
async function goBackToResults(page: Page, resources: ResourcesPage): Promise<void> {
  const reads = await recordScriptReads(page);
  await page.goBack({ waitUntil: "networkidle" });
  await expect(page).toHaveURL(/\/ui\/resources\?url=/);
  await resources.results.waitDone();
  expect(reads.count(), "the page made script reads after Back").toBeGreaterThan(0);
  expect(reads.cached(), "script reads answered from the disk cache after Back").toEqual([]);
}

// Deregisters a tenant this file provisioned. A second registered tenant puts
// the tenant picker in the sidebar of every later page, which other specs
// (the 768 px rail check in chrome.spec.ts) do not expect.
async function removeTenant(page: Page, tenants: TenantsPage, id: string): Promise<void> {
  await tenants.goto();
  // Nothing to remove when provisioning never started.
  if ((await tenants.row(id).count()) === 0) return;
  const button = tenants.deleteButton(id);
  await button.waitFor({ timeout: 300_000 });
  await button.click();
  await acceptConfirm(page);
  await expect(tenants.row(id).locator(".tag--muted")).toBeVisible({ timeout: 60_000 });
}

// The tenant choice persists server-side, so always leave the suite on the
// default tenant, also when a test fails after the switch.
test.afterEach(async ({ page, chrome }) => {
  await page.goto("/ui", { waitUntil: "networkidle" });
  try {
    if ((await chrome.tenantSelector.count()) > 0 && (await chrome.currentTenant()) !== "default") {
      await chrome.selectTenant("default");
    }
  } catch {
    // No picker (single-tenant phase): nothing to restore.
  }
});

test("Back after a delete lists the rows the server has now", async ({
  page,
  request,
  resources,
}) => {
  const family = `BackDelete${RUN}`;
  const kept = await createResource(request, "Patient", { name: [{ family }] });
  const gone = await createResource(request, "Patient", { name: [{ family }] });
  try {
    await waitSearchable(request, "Patient", kept);
    await waitSearchable(request, "Patient", gone);

    await page.goto(deepLink(family), { waitUntil: "networkidle" });
    await resources.results.waitDone();
    await expect(row(resources, kept)).toHaveCount(1);
    await expect(row(resources, gone)).toHaveCount(1);

    await page.goto("/ui", { waitUntil: "networkidle" });
    await deleteResources(request, "Patient", [gone]);
    await expect
      .poll(
        async () => {
          const res = await request.get(`/Patient?_id=${gone}&_summary=count`, {
            headers: { Accept: FHIR_JSON },
          });
          return res.ok() ? ((await res.json()).total as number) : -1;
        },
        { timeout: 15_000 },
      )
      .toBe(0);

    await goBackToResults(page, resources);
    await expect(row(resources, kept)).toHaveCount(1);
    await expect(row(resources, gone)).toHaveCount(0);
  } finally {
    await deleteResources(request, "Patient", [kept, gone]);
  }
});

test("Back after a tenant switch lists the selected tenant's rows", async ({
  page,
  request,
  resources,
  chrome,
  tenants,
}) => {
  // Provisioning a tenant seeds its conformance resources, which dominates
  // the run time (see tenants.spec.ts).
  test.setTimeout(900_000);
  await tenants.goto();
  if (await tenants.unavailableNotice.isVisible().catch(() => false)) {
    test.skip(true, "no tenant store on this backend");
  }

  const family = `BackTenant${RUN}`;
  const created: { inDefault?: string; inExtra?: string } = {};
  try {
    await tenants.addTenant(EXTRA_TENANT);

    // The same family name in both tenants: one search URL, two answers.
    created.inDefault = await createResource(request, "Patient", { name: [{ family }] });
    created.inExtra = await createResource(request, "Patient", { name: [{ family }] }, EXTRA_TENANT);
    await waitSearchable(request, "Patient", created.inDefault);
    await waitSearchable(request, "Patient", created.inExtra, EXTRA_TENANT);

    await page.goto(deepLink(family), { waitUntil: "networkidle" });
    await resources.results.waitDone();
    await expect(row(resources, created.inDefault)).toHaveCount(1);
    await expect(row(resources, created.inExtra)).toHaveCount(0);

    // The switch redirects to the page's path without its query, so the
    // deep link is one step back in the history.
    await chrome.selectTenant(EXTRA_TENANT);
    await expect(page).not.toHaveURL(/\?url=/);

    await goBackToResults(page, resources);
    await expect(page.locator('meta[name="hfs-tenant"]')).toHaveAttribute("content", EXTRA_TENANT);
    await expect(row(resources, created.inExtra)).toHaveCount(1);
    await expect(row(resources, created.inDefault)).toHaveCount(0);
  } finally {
    if (created.inDefault) await deleteResources(request, "Patient", [created.inDefault]);
    if (created.inExtra) await deleteResources(request, "Patient", [created.inExtra], EXTRA_TENANT);
    // Back on the default tenant before deregistering the selected one.
    await page.goto("/ui", { waitUntil: "networkidle" });
    if ((await chrome.tenantSelector.count()) > 0 && (await chrome.currentTenant()) !== "default") {
      await chrome.selectTenant("default");
    }
    await removeTenant(page, tenants, EXTRA_TENANT);
  }
});
