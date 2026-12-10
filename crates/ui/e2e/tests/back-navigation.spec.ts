import { test, expect } from "../pages/fixtures";
import { createResource, deleteResources, waitSearchable } from "../pages/api";
import type { Locator } from "@playwright/test";
import type { ResourcesPage } from "../pages/resources";

// #3765: the rows of a result list come from a FHIR search the page makes
// from script. The tenant travels in a request header, so the browser's HTTP
// cache stores the response under the URL alone and could answer a Back
// navigation with rows read before a delete, or read for another tenant.
// These tests go Back and assert the rows are the server's current ones.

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

    await page.goBack({ waitUntil: "networkidle" });
    await expect(page).toHaveURL(/\/ui\/resources\?url=/);
    await resources.results.waitDone();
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
  test.setTimeout(600_000);
  await tenants.goto();
  if (await tenants.unavailableNotice.isVisible().catch(() => false)) {
    test.skip(true, "no tenant store on this backend");
  }
  await tenants.addTenant(EXTRA_TENANT);

  // The same family name in both tenants: one search URL, two answers.
  const family = `BackTenant${RUN}`;
  const inDefault = await createResource(request, "Patient", { name: [{ family }] });
  const inExtra = await createResource(request, "Patient", { name: [{ family }] }, EXTRA_TENANT);
  try {
    await waitSearchable(request, "Patient", inDefault);
    await waitSearchable(request, "Patient", inExtra, EXTRA_TENANT);

    await page.goto(deepLink(family), { waitUntil: "networkidle" });
    await resources.results.waitDone();
    await expect(row(resources, inDefault)).toHaveCount(1);
    await expect(row(resources, inExtra)).toHaveCount(0);

    // The switch redirects to the page's path without its query, so the
    // deep link is one step back in the history.
    await chrome.selectTenant(EXTRA_TENANT);
    await expect(page).not.toHaveURL(/\?url=/);

    await page.goBack({ waitUntil: "networkidle" });
    await expect(page).toHaveURL(/\/ui\/resources\?url=/);
    await expect(page.locator('meta[name="hfs-tenant"]')).toHaveAttribute("content", EXTRA_TENANT);
    await resources.results.waitDone();
    await expect(row(resources, inExtra)).toHaveCount(1);
    await expect(row(resources, inDefault)).toHaveCount(0);
  } finally {
    await deleteResources(request, "Patient", [inDefault]);
    await deleteResources(request, "Patient", [inExtra], EXTRA_TENANT);
  }
});
