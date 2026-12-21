import { beforeEach, describe, expect, it, vi } from "vitest";
import { DOMWrapper, flushPromises } from "@vue/test-utils";
import { mountWith } from "@/test/render";
import SaveSheet from "./SaveSheet.vue";
import { ApiError } from "@/api/errors";
import type { Account, Status } from "@/api/entities";
import type { Collection } from "@/api/entities";

vi.mock("@/api/collections", () => ({
  addCollectionStatus: vi.fn(),
  createCollection: vi.fn(),
  listCollections: vi.fn(),
  removeCollectionStatus: vi.fn(),
  statusCollections: vi.fn(),
}));
vi.mock("@/api/statuses", () => ({
  bookmark: vi.fn(),
  unbookmark: vi.fn(),
}));

import {
  addCollectionStatus,
  createCollection,
  listCollections,
  removeCollectionStatus,
  statusCollections,
} from "@/api/collections";
import { bookmark, unbookmark } from "@/api/statuses";

function account(): Account {
  return {
    id: "7",
    username: "alice",
    acct: "alice",
    display_name: "Alice",
    avatar: "",
    url: "https://x.test/@alice",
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
    items_count: 1,
    created_at: new Date().toISOString(),
    updated_at: new Date().toISOString(),
    account: account(),
    source: "local",
    subscribed: null,
    ...over,
  };
}

function status(over: Partial<Status> = {}): Status {
  return {
    id: "1",
    uri: "https://x.test/s/1",
    url: "https://x.test/s/1",
    account: account(),
    content: "<p>hello</p>",
    created_at: new Date().toISOString(),
    edited_at: null,
    visibility: "public",
    sensitive: false,
    spoiler_text: "",
    media_attachments: [],
    mentions: [],
    tags: [],
    emojis: [],
    card: null,
    poll: null,
    application: null,
    language: "en",
    in_reply_to_id: null,
    in_reply_to_account_id: null,
    reblog: null,
    replies_count: 0,
    reblogs_count: 0,
    favourites_count: 0,
    quotes_count: 0,
    quote_id: null,
    quote: null,
    reblogged: false,
    favourited: false,
    bookmarked: false,
    pinned: false,
    muted: false,
    pleroma: { emoji_reactions: [] },
    ...over,
  } as Status;
}

function field(testid: string): DOMWrapper<HTMLElement> {
  const el = document.body.querySelector<HTMLElement>(
    `[data-testid='${testid}']`,
  );
  expect(el).toBeTruthy();
  return new DOMWrapper(el!);
}

async function openSheet(s = status()) {
  const mounted = mountWith(SaveSheet, { props: { status: s } });
  await flushPromises();
  return mounted;
}

describe("SaveSheet", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    document.body.innerHTML = "";
    vi.mocked(listCollections).mockResolvedValue([collection()]);
    vi.mocked(statusCollections).mockResolvedValue([collection()]);
    vi.mocked(addCollectionStatus).mockResolvedValue({});
    vi.mocked(removeCollectionStatus).mockResolvedValue({});
    vi.mocked(bookmark).mockResolvedValue(status({ bookmarked: true }));
    vi.mocked(unbookmark).mockResolvedValue(status());
  });

  it("renders the bookmark row and one checked row per collection", async () => {
    const { wrapper } = await openSheet(status({ bookmarked: true }));
    expect(field("save-bookmarks-row").text()).toContain("Bookmarks");
    expect(field("save-collection-11").text()).toContain("Recipes");
    expect(
      (field("save-bookmarks-row").find("input").element as HTMLInputElement)
        .checked,
    ).toBe(true);
    expect(
      (field("save-collection-11").find("input").element as HTMLInputElement)
        .checked,
    ).toBe(true);
    wrapper.unmount();
  });

  it("toggles bookmarks through the existing API and writes the flag through", async () => {
    const s = status({ bookmarked: true });
    const { wrapper } = await openSheet(s);
    await field("save-bookmarks-row").find("input").trigger("change");
    await flushPromises();
    expect(unbookmark).toHaveBeenCalledWith("1");
    expect(s.bookmarked).toBe(false);
    expect(wrapper.emitted("updated")?.[0]).toEqual([s]);
    wrapper.unmount();
  });

  it("toggles collection membership immediately", async () => {
    const { wrapper } = await openSheet();
    await field("save-collection-11").find("input").trigger("change");
    await flushPromises();
    expect(removeCollectionStatus).toHaveBeenCalledWith("11", "1");
    expect(
      (field("save-collection-11").find("input").element as HTMLInputElement)
        .checked,
    ).toBe(false);
    wrapper.unmount();
  });

  it("creates a collection inline and adds the status", async () => {
    const created = collection({ id: "12", title: "Read later" });
    vi.mocked(createCollection).mockResolvedValue(created);
    const { wrapper } = await openSheet();
    field("save-new-open").element.click();
    await flushPromises();
    const input = document.body.querySelector<HTMLInputElement>(
      "[data-testid='save-new-collection'] input[type='text']",
    )!;
    input.value = "Read later";
    input.dispatchEvent(new Event("input"));
    const select = document.body.querySelector<HTMLSelectElement>(
      "[data-testid='save-new-collection'] select",
    )!;
    select.value = "public";
    select.dispatchEvent(new Event("change"));
    document
      .querySelector<HTMLFormElement>("[data-testid='save-new-collection']")!
      .dispatchEvent(new Event("submit", { cancelable: true }));
    await flushPromises();
    expect(createCollection).toHaveBeenCalledWith({
      title: "Read later",
      visibility: "public",
    });
    expect(addCollectionStatus).toHaveBeenCalledWith("12", "1");
    wrapper.unmount();
  });

  it("keeps a newly created collection visible when the initial add fails", async () => {
    const created = collection({ id: "12", title: "Read later" });
    vi.mocked(createCollection).mockResolvedValue(created);
    vi.mocked(addCollectionStatus).mockRejectedValue(
      new ApiError("The author does not allow collection", 403, {
        error: "The author does not allow collection",
      }),
    );
    const { wrapper } = await openSheet();
    field("save-new-open").element.click();
    await flushPromises();
    const input = document.body.querySelector<HTMLInputElement>(
      "[data-testid='save-new-collection'] input[type='text']",
    )!;
    input.value = "Read later";
    input.dispatchEvent(new Event("input"));
    document
      .querySelector<HTMLFormElement>("[data-testid='save-new-collection']")!
      .dispatchEvent(new Event("submit", { cancelable: true }));
    await flushPromises();
    expect(field("save-collection-12").text()).toContain("Read later");
    expect(
      (field("save-collection-12").find("input").element as HTMLInputElement)
        .checked,
    ).toBe(false);
    expect(document.body.textContent).toContain(
      "The author does not allow collection",
    );
    wrapper.unmount();
  });

  it("shows the server's 403/422 message when a collection toggle fails", async () => {
    vi.mocked(removeCollectionStatus).mockRejectedValue(
      new ApiError("The author does not allow collection", 403, {
        error: "The author does not allow collection",
      }),
    );
    const { wrapper } = await openSheet();
    await field("save-collection-11").find("input").trigger("change");
    await flushPromises();
    expect(document.body.textContent).toContain(
      "The author does not allow collection",
    );
    expect(
      (field("save-collection-11").find("input").element as HTMLInputElement)
        .checked,
    ).toBe(true);
    wrapper.unmount();
  });
});
