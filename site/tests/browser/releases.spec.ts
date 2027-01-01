import { expect, test } from "@playwright/test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { loadMetadata } from "../../src/content/metadata";
import { href, repoRoot } from "../../src/content/paths";

const records = loadMetadata().filter((page) => page.layout === "archive");

test("homepage release notes open the root changelog with working upgrade links", async ({
  page,
}) => {
  await page.goto("");
  await expect(
    page
      .locator(".home-content")
      .getByRole("link", { name: "release notes", exact: true }),
  ).toHaveAttribute("href", "/Wisp/changelog.html");
  await page
    .getByRole("contentinfo")
    .getByRole("link", { name: "Changelog", exact: true })
    .click();
  await expect(page.getByRole("heading", { level: 1 })).toHaveText("Changelog");
  // Comparing every release heading to the authoritative file catches stale copies.
  const headings = readFileSync(join(repoRoot, "CHANGELOG.md"), "utf8")
    .split("\n")
    .filter((line) => line.startsWith("## "))
    .map((line) => line.slice(3));
  await expect(page.locator("article h2")).toHaveText(headings);
  await expect(
    page.getByRole("link", { name: "Edit this page", exact: true }),
  ).toHaveAttribute(
    "href",
    "https://github.com/whanyu1212/Wisp/edit/main/CHANGELOG.md",
  );
  await page
    .locator("article")
    .getByRole("link", { name: "0.3 upgrade guide", exact: true })
    .click();
  await expect(page).toHaveURL(/\/Wisp\/guide\/upgrading-to-0\.3.html$/);
  for (const [route, anchor] of [
    ["guide/upgrading-to-0.3.html", "going-back-to-024"],
    ["guide/upgrading.html", "going-back-to-010"],
  ] as const) {
    await page.goto(route);
    await expect(page.locator('meta[name="robots"]')).toHaveAttribute(
      "content",
      "noindex",
    );
    await expect(page.locator("[data-pagefind-body]")).toHaveCount(0);
    await expect(page.locator("article")).toContainText(
      "Historical upgrade guide",
    );
    await expect(page.locator(`article [id="${anchor}"]`)).toHaveCount(1);
    await expect(
      page.locator(
        `.mobile-navigation a[href="${href(route)}"], .sidebar a[href="${href(route)}"]`,
      ),
    ).toHaveCount(0);
  }
});

for (const [id, heading] of [
  ["030--unreleased", "0.3.0 — 2026-10-22"],
  ["031--unreleased", "0.3.1 — 2026-10-23"],
  ["040--unreleased", "0.4.0 — 2026-10-25"],
  ["050--unreleased", "0.5.0 — 2026-10-27"],
  ["060--unreleased", "0.6.0 — 2026-11-07"],
  ["061--unreleased", "0.6.1 — 2026-11-08"],
  ["070--unreleased", "0.7.0 — 2026-11-10"],
  ["080--unreleased", "0.8.0 — 2026-11-11"],
  ["081--unreleased", "0.8.1 — 2026-11-11"],
  ["090--unreleased", "0.9.0 — 2026-11-12"],
  ["091--unreleased", "0.9.1 — 2026-11-13"],
  ["092--unreleased", "0.9.2 — 2026-11-13"],
  ["0100--unreleased", "0.10.0 — 2026-11-14"],
  ["0101--unreleased", "0.10.1 — 2026-11-15"],
  ["0110--unreleased", "0.11.0 — 2026-11-16"],
  ["0120--unreleased", "0.12.0 — 2026-11-16"],
  ["0130--unreleased", "0.13.0 — 2026-11-17"],
  ["0140--unreleased", "0.14.0 — 2026-11-19"],
  ["0141--unreleased", "0.14.1 — 2026-11-19"],
  ["0142--unreleased", "0.14.2 — 2026-11-20"],
  ["0150--unreleased", "0.15.0 — 2026-11-21"],
  ["0160--unreleased", "0.16.0 — 2026-11-21"],
  ["0161--unreleased", "0.16.1 — 2026-11-21"],
  ["0162--unreleased", "0.16.2 — 2026-11-22"],
  ["0163--unreleased", "0.16.3 — 2026-11-22"],
  ["0164--unreleased", "0.16.4 — 2026-11-22"],
  ["0165--unreleased", "0.16.5 — 2026-11-22"],
  ["0166--unreleased", "0.16.6 — 2026-11-23"],
  ["0167--unreleased", "0.16.7 — 2026-11-23"],
  ["0168--unreleased", "0.16.8 — 2026-11-23"],
  ["0169--unreleased", "0.16.9 — 2026-11-26"],
  ["01610--unreleased", "0.16.10 — 2026-11-26"],
  ["01611--unreleased", "0.16.11 — 2026-11-27"],
  ["01612--unreleased", "0.16.12 — 2026-11-27"],
  ["01613--unreleased", "0.16.13 — 2026-11-28"],
  ["0170--unreleased", "0.17.0 — 2026-11-29"],
  ["0171--unreleased", "0.17.1 — 2026-11-30"],
  ["0172--unreleased", "0.17.2 — 2026-11-30"],
  ["0180--unreleased", "0.18.0 — 2026-12-02"],
  ["0181--unreleased", "0.18.1 — 2026-12-02"],
  ["0190--unreleased", "0.19.0 — 2026-12-05"],
  ["0191--unreleased", "0.19.1 — 2026-12-05"],
  ["0192--unreleased", "0.19.2 — 2026-12-21"],
  ["0200--unreleased", "0.20.0 — 2026-12-23"],
  ["0210--unreleased", "0.21.0 — 2026-12-27"],
  ["0220--unreleased", "0.22.0 — 2026-12-28"],
  ["0230--unreleased", "0.23.0 — 2026-12-28"],
  ["0231--unreleased", "0.23.1 — 2026-12-29"],
  ["0240--unreleased", "0.24.0 — 2026-12-29"],
  ["0250--unreleased", "0.25.0 — 2026-12-30"],
  ["0260--unreleased", "0.26.0 — 2026-12-31"],
  ["0261--unreleased", "0.26.1 — 2026-12-31"],
  ["0262--unreleased", "0.26.2 — 2027-01-01"],
]) {
  test(`dated changelog heading keeps its old anchor ${id}`, async ({
    page,
  }) => {
    await page.goto(`changelog.html#${id}`);
    const anchor = page.locator(`article [id="${id}"]`);
    await expect(anchor).toHaveCount(1);
    await expect(anchor.locator("xpath=following::h2[1]")).toHaveText(heading);
  });
}

test("development exposes every historical release through a non-indexed archive", async ({
  page,
}) => {
  await page.goto("contributing/index.html");
  await expect(page.locator("article h1#contributing")).toHaveText(
    "Development",
  );
  await page
    .getByRole("link", { name: "release record archive", exact: true })
    .click();
  await expect(page).toHaveURL(/\/Wisp\/maintainers\/releases\/$/);
  await expect(
    page.locator('.sidebar a[href="/Wisp/contributing/"]'),
  ).toHaveText("Development");
  await expect(page.locator('meta[name="robots"]')).toHaveAttribute(
    "content",
    "noindex",
  );
  await expect(page.locator("[data-pagefind-body]")).toHaveCount(0);
  const urls = await page
    .locator("article li a")
    .evaluateAll((links) => links.map((link) => link.getAttribute("href")));
  expect(urls.sort()).toEqual(
    records.map((record) => href(record.route)).sort(),
  );
  for (const record of records) {
    await page.goto(href(record.route));
    await expect(page.locator('meta[name="robots"]')).toHaveAttribute(
      "content",
      "noindex",
    );
    await expect(page.locator("[data-pagefind-body]")).toHaveCount(0);
    await expect(page.locator("article h1")).toHaveCount(1);
    await expect(
      page.locator(
        `.mobile-navigation a[href="${href(record.route)}"], .sidebar a[href="${href(record.route)}"]`,
      ),
    ).toHaveCount(0);
  }
});

test("old release URLs retain fragment redirects and an explicit no-JavaScript destination", async ({
  page,
  browser,
}) => {
  // Release docs moved from contributing/ keep their old URLs; newer ones never had one.
  const record = records.find((page) => page.legacySource)!;
  await page.goto(href(record.route));
  const id = await page.locator("article h1").getAttribute("id");
  expect(record.legacySource).toMatch(/^contributing\//);
  const old = `/Wisp/${record.legacySource!.replace(/\.md$/, ".html")}#${id}`;
  await page.goto(old);
  await expect(page).toHaveURL(
    `http://127.0.0.1:4322${href(record.route)}#${id}`,
  );
  const context = await browser.newContext({ javaScriptEnabled: false });
  try {
    const fallback = await context.newPage();
    await fallback.goto(`http://127.0.0.1:4322${old}`);
    await expect(fallback.locator("#destination")).toHaveAttribute(
      "href",
      href(record.route),
    );
    await expect(
      fallback.locator(`a[href="${href(record.route)}#${id}"]`),
    ).toHaveCount(1);
    await expect(fallback.locator("[data-pagefind-body]")).toHaveCount(0);
  } finally {
    await context.close();
  }
});
