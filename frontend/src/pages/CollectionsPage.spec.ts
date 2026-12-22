import { beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises } from "@vue/test-utils";
import { mountWith } from "@/test/render";
import CollectionsPage from "./CollectionsPage.vue";
import { ApiError } from "@/api/errors";
import { useAuthStore } from "@/stores/auth";
import type { Account } from "@/api/entities";
import type { Collection } from "@/api/entities";

vi.mock("@/api/collections", () => ({
  createCollection: vi.fn(),
  deleteCollection: vi.fn(),
  followCollection: vi.fn(),
  followRemoteCollection: vi.fn(),
  getCollection: vi.fn(),
  getRemoteCollection: vi.fn(),
  listCollections: vi.fn(),
  listCollectionStatuses: vi.fn(),
  listRemoteCollectionStatuses: vi.fn(),
  ownerFollowCollection: vi.fn(),
  ownerUnfollowCollection: vi.fn(),
  refreshRemoteCollection: vi.fn(),
  removeCollectionStatus: vi.fn(),
  unfollowCollection: vi.fn(),
  unfollowRemoteCollection: vi.fn(),
  updateCollection: vi.fn(),
}));

import {
  getRemoteCollection,
  listCollections,
  listRemoteCollectionStatuses,
  refreshRemoteCollection,
  updateCollection,
} from "@/api/collections";

function account(over: Partial<Account> = {}): Account {
  return {
    id: "7",
    username: "alice",
    acct: "alice",
    display_name: "Alice",
    avatar: "",
    url: "https://x.test/@alice",
    ...over,
  } as Account;
}

function collection(over: Partial<Collection> = {}): Collection {
  return {
    id: "11",
    title: "Recipes",
    description: null,
    visibility: "private",
    curation: "closed",
    sensitive: false,
    items_count: 2,
    created_at: new Date().toISOString(),
    updated_at: new Date().toISOString(),
    account: account(),
    source: "local",
    subscribed: null,
    ...over,
  };
}

const remote = collection({
  id: "remote:99",
  title: "Remote photos",
  visibility: "public",
  source: "pixelfed.example",
  uri: "https://pixelfed.example/collections/9",
  subscribed: "pull",
  last_fetched_at: "2026-01-01T00:00:00Z",
});

async function openPage() {
  const mounted = mountWith(CollectionsPage);
  await mounted.router.push("/collections");
  await flushPromises();
  return mounted;
}

describe("CollectionsPage", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    document.body.innerHTML = "";
    const auth = useAuthStore();
    auth.setToken("t");
    auth.account = account() as never;
    vi.mocked(listCollections).mockImplementation((following = false) =>
      Promise.resolve(following ? [remote] : [collection()]),
    );
  });

  it("renders Mine and Following tabs with their collections", async () => {
    const { wrapper } = await openPage();
    expect(wrapper.text()).toContain("Mine");
    expect(wrapper.text()).toContain("Following");
    expect(wrapper.text()).toContain("Recipes");
    const followingTab = wrapper
      .findAll(".tabs button")
      .find((b) => b.text() === "Following")!;
    await followingTab.trigger("click");
    await flushPromises();
    expect(wrapper.text()).toContain("Remote photos");
    expect(wrapper.text()).toContain("pixelfed.example");
    wrapper.unmount();
  });

  it("shows pull refresh state and checks for updates", async () => {
    vi.mocked(refreshRemoteCollection).mockResolvedValue({
      ...remote,
      last_fetched_at: "2026-01-02T00:00:00Z",
    });
    const { wrapper } = await openPage();
    await wrapper
      .findAll(".tabs button")
      .find((b) => b.text() === "Following")!
      .trigger("click");
    await flushPromises();
    expect(
      wrapper.find("[data-testid='collection-last-fetched']").text(),
    ).toContain("Last updated");
    await wrapper.find("[data-testid='collection-refresh']").trigger("click");
    await flushPromises();
    expect(refreshRemoteCollection).toHaveBeenCalledWith(
      "https://pixelfed.example/collections/9",
    );
    wrapper.unmount();
  });

  it("opens a followed remote collection through the cached detail endpoints", async () => {
    vi.mocked(getRemoteCollection).mockResolvedValue(remote);
    vi.mocked(listRemoteCollectionStatuses).mockResolvedValue({ items: [] });
    const { wrapper, router } = await openPage();
    await wrapper
      .findAll(".tabs button")
      .find((b) => b.text() === "Following")!
      .trigger("click");
    await flushPromises();
    const link = wrapper.find("a.collection-card__title");
    expect(link.text()).toBe("Remote photos");
    await link.trigger("click");
    await flushPromises();
    expect(router.currentRoute.value.name).toBe("collection");
    expect(getRemoteCollection).toHaveBeenCalledWith("remote:99");
    expect(listRemoteCollectionStatuses).toHaveBeenCalledWith(
      "remote:99",
      expect.objectContaining({ max_id: undefined }),
    );
    expect(wrapper.text()).toContain("Remote photos");
    wrapper.unmount();
  });

  it("shows the widening note and the 409 status id list", async () => {
    vi.mocked(updateCollection).mockRejectedValue(
      new ApiError("Some posts cannot be shared", 409, {
        error: "Some posts cannot be shared",
        status_ids: ["10", "12"],
      }),
    );
    const { wrapper } = await openPage();
    const edit = wrapper.findAll("button").find((b) => b.text() === "Edit")!;
    await edit.trigger("click");
    await flushPromises();
    const select = document.body.querySelector<HTMLSelectElement>(
      "[data-testid='collection-visibility']",
    )!;
    select.value = "public";
    select.dispatchEvent(new Event("change"));
    await flushPromises();
    expect(document.body.textContent).toContain(
      "Existing items are not pushed to followers.",
    );
    document
      .querySelector<HTMLFormElement>("[data-testid='collection-form']")!
      .dispatchEvent(new Event("submit", { cancelable: true }));
    await flushPromises();
    expect(updateCollection).toHaveBeenCalledWith(
      "11",
      expect.objectContaining({ visibility: "public" }),
    );
    expect(document.body.textContent).toContain("Some posts cannot be shared");
    const ids = document.body.querySelector(
      "[data-testid='collection-conflict-ids']",
    );
    expect(ids?.textContent).toContain("10");
    expect(ids?.textContent).toContain("12");
    wrapper.unmount();
  });

  it("sends an empty string when clearing a description", async () => {
    vi.mocked(listCollections).mockImplementation((following = false) =>
      Promise.resolve(
        following ? [] : [collection({ description: "Existing notes" })],
      ),
    );
    vi.mocked(updateCollection).mockResolvedValue(collection());
    const { wrapper } = await openPage();
    const edit = wrapper.findAll("button").find((b) => b.text() === "Edit")!;
    await edit.trigger("click");
    await flushPromises();

    const inputs = document.body.querySelectorAll<HTMLInputElement>(
      "[data-testid='collection-form'] input",
    );
    expect(inputs.length).toBeGreaterThanOrEqual(2);
    inputs[1].value = "";
    inputs[1].dispatchEvent(new Event("input"));
    document
      .querySelector<HTMLFormElement>("[data-testid='collection-form']")!
      .dispatchEvent(new Event("submit", { cancelable: true }));
    await flushPromises();

    expect(updateCollection).toHaveBeenCalledWith(
      "11",
      expect.objectContaining({ description: "" }),
    );
    expect(wrapper.text()).not.toContain("Existing notes");
    wrapper.unmount();
  });

  it("treats local to followers-only as federation widening", async () => {
    vi.mocked(listCollections).mockImplementation((following = false) =>
      Promise.resolve(following ? [] : [collection({ visibility: "local" })]),
    );
    const { wrapper } = await openPage();
    const edit = wrapper.findAll("button").find((b) => b.text() === "Edit")!;
    await edit.trigger("click");
    await flushPromises();
    const select = document.body.querySelector<HTMLSelectElement>(
      "[data-testid='collection-visibility']",
    )!;
    select.value = "followers_only";
    select.dispatchEvent(new Event("change"));
    await flushPromises();
    expect(document.body.textContent).toContain(
      "Existing items are not pushed to followers.",
    );
    select.value = "local";
    select.dispatchEvent(new Event("change"));
    await flushPromises();
    expect(document.body.textContent).not.toContain(
      "Existing items are not pushed to followers.",
    );
    wrapper.unmount();
  });
});
