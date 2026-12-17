import { beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises } from "@vue/test-utils";
import { mountWith } from "@/test/render";
import { useInstanceStore } from "@/stores/instance";
import type { Account } from "@/api/entities";
import DirectoryPage from "./DirectoryPage.vue";

vi.mock("@/api/directory", async (orig) => {
  const m = await orig<typeof import("@/api/directory")>();
  return { ...m, listDirectory: vi.fn() };
});
import { listDirectory } from "@/api/directory";

function account(id: string, over: Partial<Account> = {}): Account {
  return {
    id,
    username: `user${id}`,
    acct: `user${id}`,
    display_name: `User ${id}`,
    note: "",
    url: `https://test.local/@user${id}`,
    avatar: "",
    header: "",
    locked: false,
    bot: false,
    created_at: "2026-01-01T00:00:00Z",
    followers_count: Number(id),
    following_count: 0,
    statuses_count: 0,
    fields: [],
    emojis: [],
    ...over,
  };
}

function directoryEnabled(yonder: {
  directory_enabled?: boolean;
  directory_local_enabled?: boolean;
}) {
  useInstanceStore().entity = { yonder } as never;
}

function lastCall() {
  const calls = vi.mocked(listDirectory).mock.calls;
  return calls[calls.length - 1]?.[0];
}

describe("DirectoryPage", () => {
  beforeEach(() => {
    vi.mocked(listDirectory).mockReset().mockResolvedValue({ items: [] });
    directoryEnabled({
      directory_enabled: true,
      directory_local_enabled: true,
    });
  });

  it("defaults to the global scope and renders profile cards", async () => {
    vi.mocked(listDirectory).mockResolvedValue({
      items: [account("20"), account("10", { acct: "remote@example.social" })],
    });
    const { wrapper } = mountWith(DirectoryPage);
    await flushPromises();

    expect(listDirectory).toHaveBeenCalledWith({
      local: false,
      excludeBots: true,
      limit: 20,
      offset: 0,
    });
    const cards = wrapper.findAll("[data-testid='profile-card']");
    expect(cards).toHaveLength(2);
    expect(cards[0].text()).toContain("User 20");
    expect(cards[0].text()).toContain("20 followers");
    expect(cards[1].attributes("href")).toBe("/@remote@example.social");
  });

  it("switches to the local scope and resets pagination", async () => {
    const { wrapper } = mountWith(DirectoryPage);
    await flushPromises();
    const local = wrapper
      .findAll("button")
      .find((b) => b.text() === "This server");
    expect(local).toBeDefined();
    await local!.trigger("click");
    await flushPromises();

    expect(lastCall()).toMatchObject({ local: true, offset: 0 });
  });

  it("defaults to local when only the local directory is enabled", async () => {
    directoryEnabled({
      directory_enabled: false,
      directory_local_enabled: true,
    });
    mountWith(DirectoryPage);
    await flushPromises();

    expect(listDirectory).toHaveBeenCalledTimes(1);
    expect(lastCall()).toMatchObject({ local: true });
  });

  it("pages by offset using the API Link header", async () => {
    vi.mocked(listDirectory).mockResolvedValue({
      items: Array.from({ length: 20 }, (_, i) => account(String(i))),
      next: "https://test.local/api/v1/directory?offset=20",
    });
    const { wrapper } = mountWith(DirectoryPage);
    await flushPromises();

    expect(wrapper.findAll("[data-testid='profile-card']")).toHaveLength(20);
    await wrapper.get("[data-testid='next-page']").trigger("click");
    await flushPromises();
    expect(lastCall()).toMatchObject({ offset: 20 });
    await wrapper.get("[data-testid='prev-page']").trigger("click");
    await flushPromises();
    expect(lastCall()).toMatchObject({ offset: 0 });
  });

  it("changes the page size", async () => {
    const { wrapper } = mountWith(DirectoryPage);
    await flushPromises();
    await wrapper.get("[data-testid='per-page']").setValue("10");
    await flushPromises();

    expect(lastCall()).toMatchObject({ limit: 10, offset: 0 });
  });

  it("excludes bots by default and includes them when untoggled", async () => {
    const { wrapper } = mountWith(DirectoryPage);
    await flushPromises();
    expect(lastCall()).toMatchObject({ excludeBots: true });

    await wrapper.get("[data-testid='exclude-bots']").setValue(false);
    await flushPromises();
    expect(lastCall()).toMatchObject({ excludeBots: false, offset: 0 });
  });

  it("shows empty and error states", async () => {
    const { wrapper } = mountWith(DirectoryPage);
    await flushPromises();
    expect(wrapper.text()).toContain("No discoverable profiles yet.");

    vi.mocked(listDirectory).mockRejectedValue(new Error("directory down"));
    await wrapper.get("[data-testid='per-page']").setValue("10");
    await flushPromises();
    expect(wrapper.text()).toContain("directory down");
  });
});
