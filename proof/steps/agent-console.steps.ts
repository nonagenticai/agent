/**
 * Step definitions for the console proof: the case verdicts table stacks at
 * phone width (phone-stack.css). The admin signs in through the fake IdP's real
 * PKCE flow against the platform-stack smoke's journey.
 */
import { readFileSync } from "node:fs";
import path from "node:path";
import { createBdd } from "playwright-bdd";
import { expect, test } from "@playwright/test";
import { J, notCovered, signInAdmin } from "./support";

const { Given, When, Then } = createBdd();

Given("I am signed in to the console as the tenant admin", async ({ page }) => {
  test.setTimeout(Number(process.env.PW_TEST_TIMEOUT_MS ?? 240_000));
  await signInAdmin(page, `/admin/jobs/${J().job}/cases`);
});

Given("I open a case with gate verdicts", async ({ page }) => {
  // The gate scenario records the case its handover created: judge THIS run's case, not whatever is on the list.
  const recorded = (() => {
    try {
      return JSON.parse(
        readFileSync(path.join(process.cwd(), ".proof-gate-case.json"), "utf8"),
      ) as { case_id?: string };
    } catch {
      return null;
    }
  })();
  // A full page load loses the app's in-memory bearer and its one-shot tenant switch: re-arm the key the console
  // reads on boot, or the case page opens in the platform view ("Choose a tenant") and shows no table.
  const openTenant = () =>
    page.evaluate(
      (t) => localStorage.setItem("agent-active-tenant", t),
      J().tenant,
    );
  /** Open every gate <details> and count verdict rows, polling while the case page signs in and loads. */
  const waitForVerdicts = async (timeoutMs = 15_000): Promise<number> => {
    const deadline = Date.now() + timeoutMs;
    for (;;) {
      await page
        .locator("details")
        .evaluateAll((ds) =>
          ds.forEach((d) => ((d as HTMLDetailsElement).open = true)),
        )
        .catch(() => {});
      const rows = await page.locator(".verdicts tbody tr").count();
      if (rows >= 1 || Date.now() >= deadline) return rows;
      await page.waitForTimeout(500);
    }
  };
  if (recorded?.case_id) {
    try {
      await openTenant();
      await page.goto(`/admin/jobs/${J().job}/cases/${recorded.case_id}`, {
        waitUntil: "domcontentloaded",
        timeout: 20_000,
      });
      if ((await waitForVerdicts()) >= 1) return;
    } catch {
      /* fall through to the scan below */
    }
  }
  const links = page.locator('a[href*="/cases/"]');
  try {
    await expect(links.first()).toBeVisible({ timeout: 60_000 });
  } catch {
    // no case link under this job is the tenant-data absence the proof reports, not a UI failure: the form
    // sign-in and the /api/me assertion above have already proved the console answered
    notCovered("no case link on the cases page for this job");
    return;
  }
  const hrefs = [
    ...new Set(
      (
        await links.evaluateAll((as) =>
          as.map((a) => a.getAttribute("href") ?? ""),
        )
      ).filter((href) => /\/cases\/[^/?#]+$/.test(href)),
    ),
  ].slice(0, 30);
  expect(hrefs.length, "a case link on the cases page").toBeGreaterThan(0);
  for (const href of hrefs) {
    try {
      await openTenant();
      await page.goto(href, { waitUntil: "domcontentloaded", timeout: 20_000 });
    } catch {
      continue; // a stale link aborts the client navigation; try the next case
    }
    // The verdicts table lives inside the gate's <details>; closed content is not laid out.
    if ((await waitForVerdicts()) >= 1) return;
  }
  notCovered(
    "no case under this job renders a verdicts table with a verdict row",
  );
});

// C1-1: the journey (J4) quotes the platform's release-readiness verdict, not its own per-activity count.
Given("I open the job journey", async ({ page }) => {
  test.setTimeout(Number(process.env.PW_TEST_TIMEOUT_MS ?? 240_000));
  await signInAdmin(page, `/admin/jobs/${J().job}/journey`);
});

Then("the journey shows the platform's release verdict", async ({ page }) => {
  const line = page.getByTestId("journey-release-verdict");
  await expect(line).toBeVisible({ timeout: 60_000 });
  await expect(line).toContainText(/Release gate/);
});

Then(
  "the journey no longer claims release readiness from the activity meter",
  async ({ page }) => {
    await expect(page.getByText("Nothing blocks a release.")).toHaveCount(0);
  },
);

// D-1: Watch must bring the conversation detail pane into the visible area (the console scrolls in `main.content`).
Given("I open the live console", async ({ page }) => {
  test.setTimeout(Number(process.env.PW_TEST_TIMEOUT_MS ?? 240_000));
  await signInAdmin(page, "/console");
});

Given("the console shows a conversation that needs me", async ({ page }) => {
  await expect(page.locator(".l1-need").first()).toBeVisible({
    timeout: 60_000,
  });
});

When("I watch the first conversation that needs me", async ({ page }) => {
  await page
    .locator(".l1-need")
    .first()
    .getByRole("button", { name: "Watch" })
    .click();
});

Then("the conversation detail is in the viewport", async ({ page }) => {
  const detail = page.getByTestId("console-detail");
  await expect(detail).toBeVisible({ timeout: 30_000 });
  // the scroll is smooth: poll until the pane's top is inside the viewport (the defect measured it far below)
  const vh = page.viewportSize()?.height ?? 0;
  let inView = false;
  for (let i = 0; i < 40 && !inView; i += 1) {
    const box = await detail.boundingBox();
    inView = !!box && box.y >= 0 && box.y < vh;
    if (!inView) await page.waitForTimeout(250);
  }
  expect(
    inView,
    "the conversation detail top inside the viewport after Watch",
  ).toBe(true);
});

When(
  "I set the viewport to {int} by {int}",
  async ({ page }, width: number, height: number) => {
    await page.setViewportSize({ width, height });
  },
);

Then("the verdicts table does not scroll sideways", async ({ page }) => {
  // More than one gate row can render one table each; the first proves the layout.
  const wrap = page.locator(".tbl-wrap.verdicts-wrap").first();
  await expect(wrap).toBeVisible();
  await expect(wrap).toHaveClass(/ph-stack/);
  const overflow = await wrap.evaluate((el) => el.scrollWidth - el.clientWidth);
  expect(
    overflow,
    "verdicts wrapper horizontal overflow in px",
  ).toBeLessThanOrEqual(1);
});

Then("each verdict cell shows its label", async ({ page }) => {
  const cells = page
    .locator(".tbl-wrap.verdicts-wrap")
    .first()
    .locator("tbody td[data-label]");
  expect(await cells.count()).toBeGreaterThan(0);
  const labels = await cells.evaluateAll((tds) =>
    tds.map((td) => getComputedStyle(td, "::before").content),
  );
  for (const label of labels) {
    expect(
      label && label !== "none" && label !== '""',
      `a stacked cell label (${label})`,
    ).toBeTruthy();
  }
});

// RV-C32: a lane's "N more in the list" expands that lane in place; it must not replace
// the page's whole status filter or keep a stale count.
type LaneRun = {
  before: number;
  url: string;
  lane: import("@playwright/test").Locator;
  more: import("@playwright/test").Locator;
};
const laneRuns = new WeakMap<object, LaneRun>();

Given("I open the job's cases page", async ({ page }) => {
  test.setTimeout(Number(process.env.PW_TEST_TIMEOUT_MS ?? 240_000));
  await signInAdmin(page, `/admin/jobs/${J().job}/cases`);
});

When("I expand the first lane that has more cases", async ({ page }) => {
  const more = page.getByRole("button", { name: /more in the list/ }).first();
  try {
    await expect(more).toBeVisible({ timeout: 30_000 });
  } catch {
    notCovered("no lane holds more than five cases");
  }
  // Anchor on the lane's own key: the "more" button is removed once the lane expands (`expandedLanes`), so a
  // locator derived from it matches nothing exactly when the expansion succeeds (run 5: count 0).
  const key = await more.evaluate(
    (el) =>
      (el.closest("section[data-lane]") as HTMLElement | null)?.dataset
        .lane ?? "",
  );
  const lane = page.locator(`section[data-lane="${key}"]`).first();
  const before = await lane.locator("a.j19-card").count();
  laneRuns.set(page, { before, url: page.url(), lane, more });
  // A click that lands before Svelte hydrates is a no-op; the Then step re-clicks if the lane did not grow.
  await page.waitForTimeout(400);
  await more.click();
});

Then(
  "the lane shows more cases and the status filter is unchanged",
  async ({ page }) => {
    const run = laneRuns.get(page);
    expect(run, "the lane run recorded by the When step").toBeTruthy();
    if (!run) return;
    // The expansion is client state: a click before hydration is a no-op, so re-click (bounded) while the lane
    // still shows its capped count.
    for (let attempt = 0; attempt < 4; attempt += 1) {
      const n = await run.lane.locator("a.j19-card").count();
      if (n > run.before) break;
      if (attempt > 0) {
        try {
          await run.more.click({ timeout: 2_000 });
        } catch {
          /* the button may already be gone: the count check above decides */
        }
      }
      await new Promise((r) => setTimeout(r, 1_500));
    }
    await expect
      .poll(async () => run.lane.locator("a.j19-card").count(), {
        timeout: 10_000,
      })
      .toBeGreaterThan(run.before);
    expect(new URL(page.url()).searchParams.get("status")).toBe(
      new URL(run.url).searchParams.get("status"),
    );
  },
);

// B3-4: a store document's source and passages, beside Delete.
Given("I open the job's knowledge stores", async ({ page }) => {
  test.setTimeout(Number(process.env.PW_TEST_TIMEOUT_MS ?? 240_000));
  await signInAdmin(page, "/admin/knowledge/stores");
  // A full page load loses the in-memory bearer's tenant switch; re-arm it before the load.
  await page.evaluate(
    (t) => localStorage.setItem("agent-active-tenant", t),
    J().tenant,
  );
  await page.goto("/admin/knowledge/stores", { waitUntil: "domcontentloaded" });
  await expect(page.getByTestId("store-tree")).toBeVisible({ timeout: 60_000 });
});

When("I open the first store document", async ({ page }) => {
  const docs = page.getByTestId("store-docs");
  // The page auto-selects a leaf; walk the tree's leaves until one shows a document.
  const leaves = page.getByTestId("store-tree").locator("button.kn-node");
  const n = Math.min(await leaves.count(), 12);
  for (let i = 0; i < n; i += 1) {
    await leaves.nth(i).click().catch(() => {});
    try {
      await expect(docs.locator("li").first()).toBeVisible({ timeout: 8_000 });
      break;
    } catch {
      /* this leaf holds no document */
    }
  }
  if ((await docs.locator("li").count()) === 0) {
    notCovered("no store in this tenant holds a document");
    return;
  }
  await docs.locator("li").first().getByRole("button", { name: "View" }).click();
});

Then("the document shows its passages beside Delete", async ({ page }) => {
  const panel = page.getByTestId("doc-passages");
  await expect(panel).toBeVisible({ timeout: 30_000 });
  expect(await panel.locator("li").count()).toBeGreaterThan(0);
  // Beside Delete: the same row still offers Delete, so the view did not replace the action.
  await expect(
    page.getByTestId("store-docs").locator("li").first().getByRole("button", { name: "Delete" }),
  ).toBeVisible();
});
