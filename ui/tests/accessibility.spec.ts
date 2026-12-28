import AxeBuilder from "@axe-core/playwright";
import { expect, test } from "@playwright/test";
import { mockApi } from "./fixtures/api";
import { PAGES } from "./fixtures/pages";

// Every page can be used without seeing it, by keyboard and by voice, as far as
// a program can tell: WCAG 2.2 AA and the good practices that axe knows. In both
// themes, since each has its own colours.
const RULES = [
  "wcag2a",
  "wcag2aa",
  "wcag21a",
  "wcag21aa",
  "wcag22aa",
  "best-practice",
];

for (const theme of ["light", "dark"] as const) {
  for (const [path, heading] of PAGES) {
    test(`${path} is accessible, ${theme}`, async ({ page }) => {
      await page.emulateMedia({ colorScheme: theme, reducedMotion: "reduce" });
      await mockApi(page);
      await page.goto(path);
      await expect(page.locator("h1").first()).toContainText(heading);
      // Not while a part is still asking for what it shows
      await expect(page.locator("main [aria-busy=true]")).toHaveCount(0);
      const { violations } = await new AxeBuilder({ page })
        .withTags(RULES)
        .analyze();
      expect(
        violations.map(
          (v) =>
            `${v.id}: ${v.nodes.map((n) => `${n.target} ${n.any[0]?.message ?? ""}`).join(" | ")}`,
        ),
      ).toEqual([]);
    });
  }
}
