import { beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises } from "@vue/test-utils";
import { mountWith } from "@/test/render";
import StatusFooter from "./StatusFooter.vue";
import { useAuthStore } from "@/stores/auth";
import { useInstanceStore } from "@/stores/instance";
import type { Account, Status } from "@/api/entities";

vi.mock("@/api/statuses", async (orig) => {
  const m = await orig<typeof import("@/api/statuses")>();
  return { ...m, bookmark: vi.fn(), unbookmark: vi.fn() };
});
vi.mock("@/api/collections", () => ({
  addCollectionStatus: vi.fn(),
  createCollection: vi.fn(),
  listCollections: vi.fn().mockResolvedValue([]),
  removeCollectionStatus: vi.fn(),
  statusCollections: vi.fn().mockResolvedValue([]),
}));

import { bookmark } from "@/api/statuses";

function status(over: Partial<Status> = {}): Status {
  return {
    id: "1",
    uri: "https://x.test/s/1",
    url: "https://x.test/s/1",
    account: {
      id: "7",
      username: "alice",
      acct: "alice",
      display_name: "Alice",
      avatar: "",
      url: "https://x.test/@alice",
    } as Account,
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

function mountFooter(collectionsEnabled: boolean) {
  useAuthStore().setToken("t");
  useInstanceStore().entity = {
    yonder: { collections_enabled: collectionsEnabled },
  } as never;
  return mountWith(StatusFooter, { props: { status: status() } });
}

describe("StatusFooter collections integration", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    document.body.innerHTML = "";
  });

  it("keeps the direct bookmark toggle when collections are off", async () => {
    vi.mocked(bookmark).mockResolvedValue(status({ bookmarked: true }));
    const { wrapper } = mountFooter(false);
    await wrapper.find("[data-testid='bookmark']").trigger("click");
    await flushPromises();
    expect(bookmark).toHaveBeenCalledWith("1");
    expect(document.body.querySelector(".modal__panel")).toBeNull();
    wrapper.unmount();
  });

  it("opens the save sheet instead when collections are on", async () => {
    const { wrapper } = mountFooter(true);
    await wrapper.find("[data-testid='bookmark']").trigger("click");
    await flushPromises();
    expect(bookmark).not.toHaveBeenCalled();
    expect(document.body.textContent).toContain("Save to…");
    expect(
      document.body.querySelector("[data-testid='save-bookmarks-row']"),
    ).toBeTruthy();
    wrapper.unmount();
  });

  it("shows no save control to anonymous users", () => {
    useInstanceStore().entity = {
      yonder: { collections_enabled: true },
    } as never;
    const { wrapper } = mountWith(StatusFooter, {
      props: { status: status() },
    });
    expect(wrapper.find("[data-testid='bookmark']").exists()).toBe(false);
  });
});

describe("StatusFooter quote eligibility", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    document.body.innerHTML = "";
    useAuthStore().setToken("t");
  });

  it("emits quote for an allowed post", async () => {
    const { wrapper } = mountWith(StatusFooter, {
      props: {
        status: status({
          quote_approval: {
            automatic: ["public"],
            manual: [],
            current_user: "automatic",
          },
        }),
      },
    });
    await wrapper.find("[data-testid='quote']").trigger("click");
    expect(wrapper.emitted("quote")).toHaveLength(1);
    expect(wrapper.find("[data-testid='status-action-error']").exists()).toBe(
      false,
    );
  });

  it("explains instead of emitting when the policy blocks the viewer", async () => {
    const { wrapper } = mountWith(StatusFooter, {
      props: {
        status: status({
          quote_approval: { automatic: [], manual: [], current_user: "denied" },
        }),
      },
    });
    const btn = wrapper.find("[data-testid='quote']");
    expect(btn.attributes("aria-disabled")).toBe("true");
    expect(btn.classes()).toContain("status-footer__btn--blocked");
    await btn.trigger("click");
    expect(wrapper.emitted("quote")).toBeUndefined();
    expect(
      wrapper.find("[data-testid='status-action-error']").text(),
    ).toContain("doesn't allow quotes");
  });

  it("keeps the quote button active when eligibility is unknown (remote)", async () => {
    const { wrapper } = mountWith(StatusFooter, {
      props: {
        status: status({
          quote_approval: {
            automatic: [],
            manual: [],
            current_user: "unknown",
          },
        }),
      },
    });
    const btn = wrapper.find("[data-testid='quote']");
    expect(btn.classes()).not.toContain("status-footer__btn--blocked");
    await btn.trigger("click");
    expect(wrapper.emitted("quote")).toHaveLength(1);
  });
});

describe("StatusFooter reply eligibility", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    document.body.innerHTML = "";
    useAuthStore().setToken("t");
  });

  it("emits reply for an allowed post", async () => {
    const { wrapper } = mountWith(StatusFooter, {
      props: {
        status: status({
          interaction_policy: {
            can_reply: { automatic_approval: ["public"], manual_approval: [] },
          },
        }),
      },
    });
    await wrapper.find("[data-testid='reply']").trigger("click");
    expect(wrapper.emitted("reply")).toHaveLength(1);
    expect(wrapper.find("[data-testid='status-action-error']").exists()).toBe(
      false,
    );
  });

  it("explains instead of emitting when the policy blocks the viewer", async () => {
    const { wrapper } = mountWith(StatusFooter, {
      props: {
        status: status({
          interaction_policy: {
            can_reply: { automatic_approval: ["author"], manual_approval: [] },
          },
        }),
      },
    });
    const btn = wrapper.find("[data-testid='reply']");
    expect(btn.attributes("aria-disabled")).toBe("true");
    expect(btn.classes()).toContain("status-footer__btn--blocked");
    await btn.trigger("click");
    expect(wrapper.emitted("reply")).toBeUndefined();
    expect(
      wrapper.find("[data-testid='status-action-error']").text(),
    ).toContain("doesn't allow replies");
  });

  it("keeps the reply button active when the field is absent (remote)", async () => {
    const { wrapper } = mountWith(StatusFooter, {
      props: { status: status() },
    });
    const btn = wrapper.find("[data-testid='reply']");
    expect(btn.classes()).not.toContain("status-footer__btn--blocked");
    await btn.trigger("click");
    expect(wrapper.emitted("reply")).toHaveLength(1);
  });
});
