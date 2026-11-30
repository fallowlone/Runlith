import { expect, test } from "@playwright/test";

for (const screen of ["overview", "attention"]) {
  test(`global search keeps keyboard input from ${screen}`, async ({ page }) => {
    await page.goto("/");
    if (screen === "attention") await page.getByRole("link", { name: /Внимание/ }).click();
    await page.getByRole("searchbox").focus();
    await page.keyboard.type("TASK-0217");
    await expect(page.getByRole("searchbox")).toBeFocused();
    await expect(page.getByRole("searchbox")).toHaveValue("TASK-0217");
    await expect(page.getByRole("row", { name: /TASK-0217/ })).toHaveCount(1);
  });
}

test("live data refreshes while the daemon stays connected and static Git data is labelled", async ({ page }) => {
  await page.clock.install();
  await page.addInitScript(() => {
    let updated = false;
    window.addEventListener("fixture:update", () => { updated = true; });
    const task = () => ({ id: "LIVE-1", objective: updated ? "Updated task" : "Original task", projectId: "live", state: "READY", dependsOn: [] });
    Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {
      metadata: { currentWindow: { label: "main" } },
      invoke: async (command: string) => {
        switch (command) {
          case "connection_status": return { state: "connected", protocol: 12, daemonBuild: "fixture", clientBuild: "fixture", detail: null };
          case "list_projects": return [{ id: "live", name: updated ? "Updated project" : "Original project" }];
          case "list_tasks": return [task()];
          case "get_task": return task();
          case "list_dependencies": return [];
          case "list_human_decisions": return updated ? [{ requestId: "decision", taskId: "LIVE-1", reason: "New decision", status: "pending", options: [], recommendation: null, createdAtMs: 0, expiresAtMs: null, affectedScope: [], evidence: [], risk: "" }] : [];
          case "dashboard_load": return { layout: { version: 1, widgets: ["summary", "branch", "attention"].map((block) => ({ id: block, block, kind: "block", span: 1 })) }, recoveredCopy: null };
          default: throw new Error(`Unexpected command: ${command}`);
        }
      },
    } });
  });
  await page.goto("/");
  await expect(page.getByRole("region", { name: "Сводка" })).toContainText("Original project");
  await expect(page.locator("#branch-title").locator("..")).toContainText(/демо/);
  await page.evaluate(() => window.dispatchEvent(new Event("fixture:update")));
  await page.clock.runFor(5100);
  await expect(page.getByRole("region", { name: "Сводка" })).toContainText("Updated project");
  await expect(page.getByRole("region", { name: "Требует внимания" })).toContainText("New decision");
  await page.getByRole("link", { name: /Задачи/ }).first().click();
  await expect(page.getByRole("row", { name: /Updated task/ })).toBeVisible();
  await page.getByRole("row", { name: /Updated task/ }).click();
  await expect(page.locator("#tl-title").locator("..")).toContainText(/демо/);
});
