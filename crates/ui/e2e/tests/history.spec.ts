import { test, expect } from "../pages/fixtures";
import { createResource, deleteResources, seedTwoVersions } from "../pages/api";

// The History & Versions page (/ui/history): locate an instance, read the
// two-layer diff between versions, and — the control called out explicitly —
// the "show metadata" checkbox that folds versionId/lastUpdated churn in and
// out of the diff.

test("locating an instance loads its version rail and an adjacent diff", async ({
  history,
  request,
}) => {
  const id = await seedTwoVersions(
    request,
    "Patient",
    { name: [{ family: "HistOne" }] },
    () => ({ name: [{ family: "HistTwo" }] }),
  );

  await history.goto();
  await history.locate("Patient", id);

  // #796: the rail head is the static "Versions" label; the identity lives
  // in the path line beneath it.
  await expect(history.subject).toHaveText("Versions");
  await expect(history.path).toHaveText(`/Patient/${id}/_history`);
  await expect(history.versions).toHaveCount(2);
  await expect(history.controls).toBeVisible();
  // The default adjacent comparison shows the rename in the diff.
  await expect(history.diff).toContainText("HistTwo");
});

test("a deep link loads the history straight away", async ({ history, request }) => {
  const id = await seedTwoVersions(
    request,
    "Patient",
    { name: [{ family: "Deep" }] },
    (f) => ({ ...f, active: true }),
  );

  await history.goto({ type: "Patient", id });
  await expect(history.versions).toHaveCount(2);
});

test("a deep link that is not a type and an id fetches nothing", async ({ page }) => {
  const fetched: string[] = [];
  page.on("request", (r) => {
    if (r.resourceType() === "fetch") fetched.push(r.url());
  });
  const type = encodeURIComponent("/example.invalid/x");
  await page.goto(`/ui/history?type=${type}&id=y`, { waitUntil: "networkidle" });
  await expect(page.locator("#history-diff .history__empty")).toBeVisible();
  expect(fetched.filter((u) => u.includes("example.invalid") || u.includes("_history"))).toEqual(
    [],
  );
});

test("a deep link whose id is a dot segment fetches nothing", async ({ page }) => {
  // The browser removes "." and ".." from a path: "/Patient/../_history" is
  // the system history, "/Patient/./_history" the type's.
  for (const id of ["..", ".", "..."]) {
    const fetched: string[] = [];
    page.on("request", (r) => {
      if (r.resourceType() === "fetch") fetched.push(r.url());
    });
    await page.goto(`/ui/history?type=Patient&id=${id}`, { waitUntil: "networkidle" });
    await expect(page.locator("#history-diff .history__empty")).toBeVisible();
    expect(fetched.filter((u) => u.includes("_history")), id).toEqual([]);
  }
});

test("the 'show metadata' checkbox re-renders the diff with the metadata flag", async ({
  page,
  history,
  request,
}) => {
  const id = await seedTwoVersions(
    request,
    "Patient",
    { name: [{ family: "MetaOff" }] },
    (f) => ({ ...f, name: [{ family: "MetaOn" }] }),
  );

  await history.goto({ type: "Patient", id });
  await expect(history.diff).toContainText("MetaOn");
  await expect(history.metadataCheckbox).not.toBeChecked();

  // Checking it re-posts the diff asking for metadata to be shown; unchecking
  // asks for it to be folded away. The flag on the wire is the observable.
  const onReq = page.waitForRequest(
    (r) => r.url().endsWith("/ui/history/diff") && r.method() === "POST",
  );
  await history.metadataCheckbox.check();
  expect((await onReq).postData() ?? "").toContain("show_metadata=true");

  const offReq = page.waitForRequest(
    (r) => r.url().endsWith("/ui/history/diff") && r.method() === "POST",
  );
  await history.metadataCheckbox.uncheck();
  expect((await offReq).postData() ?? "").toContain("show_metadata=false");
});

test("picking versions from the selects re-renders the diff", async ({ history, request }) => {
  const id = await seedTwoVersions(
    request,
    "Patient",
    { name: [{ family: "SelA" }] },
    (f) => ({ ...f, name: [{ family: "SelB" }] }),
  );
  await history.goto({ type: "Patient", id });

  // Compare v1 against itself → the identical-versions banner.
  await history.chooseFrom("1");
  await history.chooseTo("1");
  await expect(history.diff).not.toContainText("SelB", { timeout: 15_000 });
});

test("issue2080 History choices synchronize defaults, rail and a newly loaded instance without extra diffs", async ({ page, history, request }) => {
  const id = await seedTwoVersions(request, "Patient", { name: [{ family: "ThemedOne" }] },
    () => ({ name: [{ family: "ThemedTwo" }] }));
  const single = await createResource(request, "Patient", { name: [{ family: "ThemedSingle" }] });
  const posts: string[] = [];
  page.on("request", req => {
    if (req.method() === "POST" && new URL(req.url()).pathname === "/ui/history/diff") posts.push(req.postData() || "");
  });
  try {
    await history.goto();
    await expect(history.fromTrigger).toBeDisabled();
    await expect(history.toTrigger).toBeDisabled();
    await history.locate("Patient", id);
    await expect(history.diff).toContainText("ThemedTwo");
    await expect(history.fromTrigger).toHaveAccessibleName("From v1");
    await expect(history.toTrigger).toHaveAccessibleName("To v2");
    await expect(history.fromSelect).toBeHidden();
    expect(posts).toHaveLength(1);

    await history.versions.nth(1).click();
    await expect(history.toTrigger).toHaveAccessibleName("To v1");
    await expect(history.diff).not.toContainText("ThemedTwo");
    expect(posts).toHaveLength(2);
    await history.chooseTo("0");
    await expect(history.toTrigger).toHaveAccessibleName("To v2");
    await expect(history.diff).toContainText("ThemedTwo");
    expect(posts).toHaveLength(3);

    await history.locate("Patient", single);
    await expect(history.versions).toHaveCount(1);
    await expect(history.fromTrigger).toHaveAccessibleName("From v1");
    await expect(history.toTrigger).toHaveAccessibleName("To v1");
    await expect(history.fromSelect.locator("option")).toHaveCount(1);
    expect(posts).toHaveLength(4);
  } finally { await deleteResources(request, "Patient", [id, single]); }
});

test("an unknown instance reports not-found, not a broken diff", async ({ history }) => {
  await history.goto();
  await history.locate("Patient", "does-not-exist-x9");
  await expect(history.diff).toContainText(/no history/i);
});

// #1674: Type Feed lists /{type}/_history for the type in the locate box and
// System Feed lists /_history; the tabs follow the ARIA tabs pattern (arrow
// keys move the selection), and a row links into that resource's versions.
test("the Type Feed and System Feed tabs list the history feeds", async ({
  page,
  history,
  request,
}) => {
  const id = await seedTwoVersions(
    request,
    "Patient",
    { name: [{ family: "FeedOne" }] },
    (f) => ({ ...f, name: [{ family: "FeedTwo" }] }),
  );
  const instancePanel = page.locator("#history-panel-instance");
  const feedPath = page.locator("#history-feed-path");
  const feedRows = page.locator("#history-feed-rows tr");
  const ownRows = page.locator("#history-feed-rows a", { hasText: `Patient/${id}` });

  await history.goto();
  await history.tab("type").click();
  await expect(history.tab("type")).toHaveAttribute("aria-selected", "true");
  await expect(history.tab("instance")).toHaveAttribute("aria-selected", "false");
  await expect(instancePanel).toBeHidden();
  await expect(feedPath).toHaveText("/Patient/_history");
  await expect(ownRows).toHaveCount(2);

  await history.tab("type").press("ArrowRight");
  await expect(history.tab("system")).toHaveAttribute("aria-selected", "true");
  await expect(history.tab("system")).toBeFocused();
  await expect(feedPath).toHaveText("/_history");
  await expect(feedRows.first()).toBeVisible();

  await history.tab("system").press("ArrowLeft");
  await expect(history.tab("type")).toHaveAttribute("aria-selected", "true");
  await expect(ownRows).toHaveCount(2);
  await ownRows.first().click();
  await expect(history.versions).toHaveCount(2);
  await expect(history.tab("instance")).toHaveAttribute("aria-selected", "true");
});

// #1759: each version is a uniform row (version, date, operation) and the two
// versions being compared carry the from/to marker.
test("version rows show version, date and operation and mark the compared pair", async ({
  history,
  request,
}) => {
  const id = await seedTwoVersions(
    request,
    "Patient",
    { name: [{ family: "RowOne" }] },
    () => ({ name: [{ family: "RowTwo" }] }),
  );

  await history.goto({ type: "Patient", id });
  await expect(history.versions).toHaveCount(2);

  const [newest, oldest] = [history.versions.nth(0), history.versions.nth(1)];
  await expect(newest.locator(".history-version__id")).toHaveText("v2");
  await expect(newest.locator(".history-version__kind")).toHaveText("current");
  await expect(oldest.locator(".history-version__id")).toHaveText("v1");
  await expect(oldest.locator(".history-version__kind")).toHaveText("created");
  for (const row of [newest, oldest]) {
    const when = (await row.locator(".history-version__when").textContent()) ?? "";
    expect(when.trim()).not.toBe("");
    expect(when).not.toContain("Invalid");
  }

  // Default comparison: newest is "to", the one before it is "from".
  await expect(newest).toHaveClass(/history-version--to/);
  await expect(oldest).toHaveClass(/history-version--from/);
});
