import { describe, expect, it, beforeEach } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { useComposeStore, type DraftEntry } from "./compose";
import { useAuthStore } from "./auth";
import type { Status } from "@/api/entities";

function status(id: string, acct: string): Status {
  return { id, account: { acct } } as Status;
}

describe("compose store", () => {
  beforeEach(() => localStorage.removeItem("yonder.compose.draft"));

  it("openReply sets in_reply_to, seeds @author and targets the card", () => {
    const c = useComposeStore();
    c.openReply(status("10", "bob@remote.test"));
    expect(c.draft.inReplyToId).toBe("10");
    expect(c.draft.replyToAcct).toBe("bob@remote.test");
    expect(c.draft.text).toBe("@bob@remote.test ");
    expect(c.openSignal).toBe(1);
    expect(c.replyTargetId).toBe("10");
    expect(c.quoteTarget).toBeNull();
  });

  it("openReply seeds the author plus the parent's mentions", () => {
    const c = useComposeStore();
    const parent = {
      id: "7",
      account: { acct: "alice@x.test" },
      mentions: [
        { id: "1", acct: "bob@y.test" },
        { id: "2", acct: "carol@z.test" },
        // A repeat of the author is deduped.
        { id: "3", acct: "alice@x.test" },
      ],
    } as Status;
    c.openReply(parent);
    expect(c.draft.text).toBe("@alice@x.test @bob@y.test @carol@z.test ");
    expect(c.draft.visibility).toBe("public");
    expect(c.draft.inReplyToId).toBe("7");
  });

  it("openReply drops the viewer from the seeded recipients", () => {
    useAuthStore().account = { acct: "me@home.test" } as never;
    const c = useComposeStore();
    const parent = {
      id: "7",
      account: { acct: "alice@x.test" },
      mentions: [
        { id: "1", acct: "me@home.test" },
        { id: "2", acct: "bob@y.test" },
      ],
    } as Status;
    c.openReply(parent);
    expect(c.draft.text).toBe("@alice@x.test @bob@y.test ");
  });

  it("openReply on the viewer's own post seeds only the others", () => {
    useAuthStore().account = { acct: "me" } as never;
    const c = useComposeStore();
    const own = { id: "8", account: { acct: "me" } } as Status;
    c.openReply(own);
    // Self-reply with no other participants: nothing to prefill.
    expect(c.draft.text).toBe("");
    expect(c.draft.inReplyToId).toBe("8");
    const parent = {
      id: "9",
      account: { acct: "me" },
      mentions: [{ id: "1", acct: "bob@y.test" }],
    } as Status;
    c.openReply(parent);
    expect(c.draft.text).toBe("@bob@y.test ");
  });

  it("openReply unwraps a boost", () => {
    const c = useComposeStore();
    const boosted = status("5", "carol");
    c.openReply({ id: "9", reblog: boosted } as Status);
    expect(c.draft.inReplyToId).toBe("5");
    expect(c.draft.replyToAcct).toBe("carol");
  });

  it("openReply inherits the parent's CW as part of the seed", () => {
    const c = useComposeStore();
    const parent = {
      id: "10",
      account: { acct: "bob@x.test" },
      spoiler_text: "nsfw",
    } as Status;
    c.openReply(parent);
    expect(c.draft.cwEnabled).toBe(true);
    expect(c.draft.spoilerText).toBe("nsfw");
    expect(c.draft.seededSpoiler).toBe("nsfw");
    // Still an untouched seed — reseeding checks ignore it.
    expect(c.isUntouchedSeed).toBe(true);
  });

  it("openReply to a CW'd own post with no mentions seeds only the CW", () => {
    useAuthStore().account = { acct: "me" } as never;
    const c = useComposeStore();
    c.openReply({
      id: "9",
      account: { acct: "me" },
      spoiler_text: "cw",
    } as Status);
    expect(c.draft.text).toBe("");
    expect(c.draft.cwEnabled).toBe(true);
    // The inherited warning alone is context, not user work.
    expect(c.isDirty).toBe(false);
  });

  it("openReply without a parent CW leaves CW off", () => {
    const c = useComposeStore();
    c.openReply({
      id: "10",
      account: { acct: "bob" },
      spoiler_text: "",
    } as Status);
    expect(c.draft.cwEnabled).toBe(false);
    expect(c.draft.spoilerText).toBe("");
    expect(c.draft.seededSpoiler).toBe("");
  });

  it("editing the inherited CW counts as user input", () => {
    const c = useComposeStore();
    c.openReply({
      id: "10",
      account: { acct: "bob" },
      spoiler_text: "nsfw",
    } as Status);
    expect(c.isUntouchedSeed).toBe(true);
    c.update({ spoilerText: "my own warning" });
    expect(c.isUntouchedSeed).toBe(false);
  });

  it("openQuote sets quote_id and opens the modal on the target", () => {
    const c = useComposeStore();
    c.openQuote(status("7", "dan"));
    expect(c.draft.quoteId).toBe("7");
    expect(c.draft.quotedAcct).toBe("dan");
    // Pinia wraps state in a reactive proxy — compare by id.
    expect(c.quoteTarget?.id).toBe("7");
    expect(c.replyTargetId).toBeNull();
  });

  it("openReply and openQuote displace each other's embed", () => {
    const c = useComposeStore();
    c.openReply(status("10", "bob"));
    c.openQuote(status("7", "dan"));
    expect(c.replyTargetId).toBeNull();
    expect(c.quoteTarget?.id).toBe("7");
    c.openReply(status("10", "bob"));
    expect(c.quoteTarget).toBeNull();
    expect(c.replyTargetId).toBe("10");
  });

  it("closeEmbed hides embedded composers but keeps the draft", () => {
    const c = useComposeStore();
    c.openReply(status("10", "bob"));
    c.update({ text: "@bob still typing" });
    c.closeEmbed();
    expect(c.replyTargetId).toBeNull();
    expect(c.quoteTarget).toBeNull();
    expect(c.draft.text).toBe("@bob still typing");
    expect(c.draft.inReplyToId).toBe("10");
  });

  it("reset clears the embedded composers", () => {
    const c = useComposeStore();
    c.openReply(status("10", "bob"));
    c.reset();
    expect(c.replyTargetId).toBeNull();
    c.openQuote(status("7", "dan"));
    c.reset();
    expect(c.quoteTarget).toBeNull();
  });

  it("openMention seeds @acct and stays public", () => {
    const c = useComposeStore();
    c.openMention("frank@y.test");
    expect(c.draft.text).toBe("@frank@y.test ");
    expect(c.draft.visibility).toBe("public");
    expect(c.openSignal).toBe(1);
  });

  it("openDirect sets direct visibility and seeds the recipient", () => {
    const c = useComposeStore();
    c.openDirect("erin@x.test");
    expect(c.draft.visibility).toBe("direct");
    expect(c.draft.text).toBe("@erin@x.test ");
  });

  it("openDirect seeds every participant for group DMs", () => {
    const c = useComposeStore();
    c.openDirect(["a@x.test", "b@y.test"]);
    expect(c.draft.visibility).toBe("direct");
    expect(c.draft.text).toBe("@a@x.test @b@y.test ");
  });

  it("openDirectReply stays direct and targets the status", () => {
    const c = useComposeStore();
    c.openDirectReply(status("42", "frank@y.test"));
    expect(c.draft.visibility).toBe("direct");
    expect(c.draft.inReplyToId).toBe("42");
    expect(c.draft.text).toBe("@frank@y.test ");
  });

  it("openDirectReply seeds every participant of the latest message", () => {
    const c = useComposeStore();
    const parent = {
      id: "7",
      account: { acct: "alice@x.test" },
      mentions: [
        { id: "1", acct: "bob@y.test" },
        { id: "2", acct: "carol@z.test" },
        // A repeat of the author is deduped.
        { id: "3", acct: "alice@x.test" },
      ],
    } as Status;
    c.openDirectReply(parent);
    expect(c.draft.text).toBe("@alice@x.test @bob@y.test @carol@z.test ");
    expect(c.draft.visibility).toBe("direct");
  });

  it("openDirectReply drops the viewer from the recipients", () => {
    useAuthStore().account = { acct: "me@home.test" } as never;
    const c = useComposeStore();
    const parent = {
      id: "7",
      account: { acct: "alice@x.test" },
      mentions: [
        { id: "1", acct: "me@home.test" },
        { id: "2", acct: "bob@y.test" },
      ],
    } as Status;
    c.openDirectReply(parent);
    expect(c.draft.text).toBe("@alice@x.test @bob@y.test ");
  });

  it("openDirectReply inherits the parent's CW as part of the seed", () => {
    const c = useComposeStore();
    c.openDirectReply({
      id: "42",
      account: { acct: "frank@y.test" },
      spoiler_text: "nsfw",
    } as Status);
    expect(c.draft.cwEnabled).toBe(true);
    expect(c.draft.spoilerText).toBe("nsfw");
    expect(c.draft.seededSpoiler).toBe("nsfw");
    expect(c.isUntouchedSeed).toBe(true);
  });

  it("isUntouchedSeed tracks seed vs typed text", () => {
    const c = useComposeStore();
    c.openDirectReply(status("42", "frank@y.test"));
    expect(c.isUntouchedSeed).toBe(true);
    // Any edit turns context into user input.
    c.update({ text: "@frank@y.test typed" });
    expect(c.isUntouchedSeed).toBe(false);
    c.reset();
    expect(c.isUntouchedSeed).toBe(false);
    c.openMention("dan@x.test");
    expect(c.isUntouchedSeed).toBe(true);
    // A CW toggle on a seed is user input too.
    c.update({ cwEnabled: true });
    expect(c.isUntouchedSeed).toBe(false);
  });

  it("clearPersisted drops draft and stash from localStorage", () => {
    const c = useComposeStore();
    c.update({ text: "dm text", visibility: "direct" });
    c.stash();
    c.update({ text: "more" });
    c.clearPersisted();
    expect(localStorage.getItem("yonder.compose.draft")).toBeNull();
    expect(localStorage.getItem("yonder.compose.stashed")).toBeNull();
  });

  it("persists the draft to localStorage", () => {
    const c = useComposeStore();
    c.update({ text: "hello", visibility: "unlisted" });
    const raw = localStorage.getItem("yonder.compose.draft");
    expect(raw).toBeTruthy();
    expect(JSON.parse(raw!)).toMatchObject({
      text: "hello",
      visibility: "unlisted",
    });
  });

  it("isDirty reflects draft content", () => {
    const c = useComposeStore();
    expect(c.isDirty).toBe(false);
    c.update({ text: "x" });
    expect(c.isDirty).toBe(true);
    c.reset();
    expect(c.isDirty).toBe(false);
  });

  it("stash/unstash parks and restores a draft", () => {
    const c = useComposeStore();
    c.update({ text: "park me" });
    c.stash();
    c.reset();
    expect(c.draft.text).toBe("");
    c.unstash();
    expect(c.draft.text).toBe("park me");
    // The stash is single-use.
    c.reset();
    c.unstash();
    expect(c.draft.text).toBe("");
  });

  it("unstash normalizes a legacy direct draft carrying a channel", () => {
    const c = useComposeStore();
    c.openGroup({ id: "20", acct: "rust@x.test" });
    localStorage.setItem(
      "yonder.compose.stashed",
      JSON.stringify({
        ...c.draft,
        visibility: "direct",
        groupId: "20",
        groupAcct: "rust@x.test",
      }),
    );
    c.unstash();
    expect(c.draft.visibility).toBe("direct");
    expect(c.draft.groupId).toBeNull();
    expect(c.draft.groupAcct).toBeNull();
  });

  it("restores a persisted draft on a fresh store", () => {
    const c = useComposeStore();
    c.update({ text: "kept", spoilerText: "cw", cwEnabled: true });
    // A new pinia mimics a reload: loadDraft runs at store creation.
    setActivePinia(createPinia());
    const fresh = useComposeStore();
    expect(fresh.draft.text).toBe("kept");
    expect(fresh.draft.cwEnabled).toBe(true);
    fresh.reset();
    expect(fresh.draft.text).toBe("");
    expect(fresh.draft.inReplyToId).toBeNull();
    expect(JSON.parse(localStorage.getItem("yonder.compose.draft")!).text).toBe(
      "",
    );
  });

  it("normalizes a persisted direct draft carrying a channel on load", () => {
    const c = useComposeStore();
    c.openGroup({ id: "20", acct: "rust@x.test" });
    localStorage.setItem(
      "yonder.compose.draft",
      JSON.stringify({
        ...c.draft,
        visibility: "direct",
        groupId: "20",
        groupAcct: "rust@x.test",
      }),
    );
    setActivePinia(createPinia());
    const fresh = useComposeStore();
    expect(fresh.draft.visibility).toBe("direct");
    expect(fresh.draft.groupId).toBeNull();
    expect(fresh.draft.groupAcct).toBeNull();
  });
});

describe("context hygiene + drafts", () => {
  beforeEach(() => {
    localStorage.removeItem("yonder.compose.draft");
    localStorage.removeItem("yonder.compose.drafts");
  });

  it("clearContext strips targeting but keeps typed text", () => {
    const c = useComposeStore();
    c.openReply(status("10", "bob@x.test"));
    c.update({ text: "@bob@x.test a real reply" });
    c.clearContext();
    expect(c.draft.inReplyToId).toBeNull();
    expect(c.draft.replyToAcct).toBeNull();
    expect(c.draft.seededText).toBe("");
    expect(c.draft.text).toBe("@bob@x.test a real reply");
    expect(c.contextIsLive).toBe(false);
  });

  it("clearContext preserves a group channel target", () => {
    const c = useComposeStore();
    c.openGroup({ id: "20", acct: "rust@x.test" });
    expect(c.hasContext).toBe(true);
    c.clearContext();
    expect(c.draft.groupId).toBe("20");
    expect(c.draft.groupAcct).toBe("rust@x.test");
    expect(c.hasContext).toBe(true);
    expect(c.contextIsLive).toBe(false);
  });

  it("switching the visibility to direct drops the channel target", () => {
    const c = useComposeStore();
    c.openGroup({ id: "20", acct: "rust@x.test" });
    expect(c.draft.groupId).toBe("20");
    c.update({ visibility: "direct" });
    expect(c.draft.groupId).toBeNull();
    expect(c.draft.groupAcct).toBeNull();
  });

  it("a channel target cannot be set on a direct draft", () => {
    const c = useComposeStore();
    c.openDirect("bob@x.test");
    c.update({ groupId: "20", groupAcct: "rust@x.test" });
    expect(c.draft.groupId).toBeNull();
    expect(c.draft.groupAcct).toBeNull();
  });

  it("clearContext collapses a seed-only shell entirely", () => {
    const c = useComposeStore();
    c.openDirectReply(status("10", "bob@x.test"));
    c.clearContext();
    expect(c.draft.text).toBe("");
    expect(c.draft.visibility).toBe("public");
    expect(c.hasContext).toBe(false);
  });

  it("clearContext drops an untouched inherited CW with the seed", () => {
    const c = useComposeStore();
    c.openReply({
      id: "10",
      account: { acct: "bob@x.test" },
      spoiler_text: "nsfw",
    } as Status);
    c.clearContext();
    expect(c.draft.cwEnabled).toBe(false);
    expect(c.draft.spoilerText).toBe("");
    expect(c.draft.seededSpoiler).toBe("");
  });

  it("clearContext keeps a CW the user changed, as their own", () => {
    const c = useComposeStore();
    c.openReply({
      id: "10",
      account: { acct: "bob@x.test" },
      spoiler_text: "nsfw",
    } as Status);
    c.update({ spoilerText: "mine" });
    c.clearContext();
    expect(c.draft.cwEnabled).toBe(true);
    expect(c.draft.spoilerText).toBe("mine");
    expect(c.draft.seededSpoiler).toBe("");
  });

  it("open* actions mark context live; reset clears it", () => {
    const c = useComposeStore();
    c.openReply(status("10", "bob"));
    expect(c.contextIsLive).toBe(true);
    c.reset();
    expect(c.contextIsLive).toBe(false);
    expect(c.hasContext).toBe(false);
  });

  it("save/load/delete draft entries round-trip", () => {
    const c = useComposeStore();
    c.update({ text: "half-written post" });
    const id = c.saveAsDraft();
    expect(id).toBeTruthy();
    expect(c.drafts).toHaveLength(1);
    expect(c.draft.refId).toBe(id);

    c.reset();
    expect(c.draft.text).toBe("");
    c.loadDraftEntry(id!);
    expect(c.draft.text).toBe("half-written post");
    expect(c.draft.refId).toBe(id);
    expect(c.contextIsLive).toBe(false); // no context on this draft

    // Saving again updates the same entry, not a new one.
    c.update({ text: "half-written post, more" });
    c.saveAsDraft();
    expect(c.drafts).toHaveLength(1);
    expect(c.drafts[0].text).toBe("half-written post, more");

    c.removeDraft(id!);
    expect(c.drafts).toHaveLength(0);
    expect(c.draft.refId).toBeNull();
  });

  it("saved drafts keep their context and revive it on load", () => {
    const c = useComposeStore();
    c.openReply(status("10", "bob"));
    const id = c.saveAsDraft();
    c.reset();
    expect(c.contextIsLive).toBe(false);
    c.loadDraftEntry(id!);
    expect(c.draft.inReplyToId).toBe("10");
    expect(c.contextIsLive).toBe(true);
  });

  it("loadDraftEntry normalizes a legacy direct draft carrying a channel", () => {
    const c = useComposeStore();
    c.openGroup({ id: "20", acct: "rust@x.test" });
    const entry: DraftEntry = {
      ...c.draft,
      visibility: "direct",
      groupId: "20",
      groupAcct: "rust@x.test",
      refId: "legacy",
      id: "legacy",
      updatedAt: new Date().toISOString(),
    };
    c.drafts.unshift(entry);
    c.reset();
    c.loadDraftEntry("legacy");
    expect(c.draft.visibility).toBe("direct");
    expect(c.draft.groupId).toBeNull();
    expect(c.draft.groupAcct).toBeNull();
  });

  it("saveAsDraft refuses an empty draft", () => {
    const c = useComposeStore();
    expect(c.saveAsDraft()).toBeNull();
    expect(c.drafts).toHaveLength(0);
  });

  it("entries persist to localStorage", () => {
    const c = useComposeStore();
    c.update({ text: "persisted" });
    c.saveAsDraft();
    const raw = localStorage.getItem("yonder.compose.drafts");
    expect(raw).toContain("persisted");
  });
});

describe("event drafts", () => {
  beforeEach(() => {
    localStorage.removeItem("yonder.compose.draft");
    localStorage.removeItem("yonder.compose.stashed");
    localStorage.removeItem("yonder.compose.drafts");
  });

  it("openEvent resets into event mode with a zoned payload", () => {
    const c = useComposeStore();
    c.update({
      text: "leftover",
      poll: {
        options: ["a", "b"],
        expiresIn: 1,
        multiple: false,
        hideTotals: false,
      },
    });
    c.openEvent();
    expect(c.draft.postType).toBe("event");
    expect(c.draft.poll).toBeNull();
    expect(c.draft.text).toBe("");
    const ev = c.draft.event;
    expect(ev).not.toBeNull();
    expect(ev!.status).toBe("scheduled");
    expect(ev!.joinMode).toBe("free");
    expect(ev!.attendeesVisibility).toBe("organizers");
    expect(c.openSignal).toBe(1);
    expect(c.contextIsLive).toBe(true);
  });

  it("event changes mark the draft dirty; an untouched shell does not", () => {
    const c = useComposeStore();
    c.openEvent();
    expect(c.isDirty).toBe(false); // shell only — no fields filled
    c.update({ event: { ...c.draft.event!, startTime: "2030-01-01T10:00" } });
    expect(c.isDirty).toBe(true);
  });

  it("persisted event drafts survive a reload", () => {
    const c = useComposeStore();
    c.openEvent();
    c.update({
      event: {
        ...c.draft.event!,
        startTime: "2030-01-01T10:00",
        categories: ["MUSIC"],
      },
    });
    const raw = localStorage.getItem("yonder.compose.draft");
    expect(raw).toContain('"postType":"event"');
    expect(raw).toContain('"categories":["MUSIC"]');
  });

  it("openGroup defaults to community-followers-only note drafts", () => {
    const c = useComposeStore();
    c.openGroup({ id: "42", acct: "rust@example.test" });
    expect(c.draft.groupId).toBe("42");
    expect(c.draft.visibility).toBe("private");
    expect(c.draft.groupAudience).toBe("community");
    expect(c.draft.postType).toBe("note");
  });

  it("openReply inherits a restricted group audience", () => {
    const c = useComposeStore();
    c.openReply({
      id: "10",
      account: { acct: "bob" },
      visibility: "private",
      yonder: {
        group: {
          id: "42",
          acct: "rust@example.test",
          audience_scope: "combined",
        },
      },
    } as Status);
    expect(c.draft.groupId).toBe("42");
    expect(c.draft.visibility).toBe("private");
    expect(c.draft.groupAudience).toBe("combined");
  });

  it("restricted group replies keep the inherited audience immutable", () => {
    const c = useComposeStore();
    c.openReply({
      id: "10",
      account: { acct: "bob" },
      visibility: "private",
      yonder: {
        group: {
          id: "42",
          acct: "rust@example.test",
          audience_scope: "combined",
        },
      },
    } as Status);
    c.update({ visibility: "public", groupAudience: "author" });
    expect(c.draft.visibility).toBe("private");
    expect(c.draft.groupAudience).toBe("combined");
  });

  it("group drafts strip incompatible microblogging-only state", () => {
    const c = useComposeStore();
    c.reset();
    c.update({
      groupId: "42",
      groupAcct: "rust",
      postType: "event",
      visibility: "private",
      poll: {
        options: ["a", "b"],
        expiresIn: 3600,
        multiple: false,
        hideTotals: false,
      },
      event: null,
    });
    expect(c.draft.postType).toBe("note");
    expect(c.draft.poll).toBeNull();
    expect(c.draft.groupAudience).toBe("community");
    c.update({ visibility: "public" });
    expect(c.draft.groupAudience).toBeNull();
    c.update({ visibility: "private", groupAudience: "combined" });
    c.update({ visibility: "local" });
    expect(c.draft.groupAudience).toBe("community");
    c.update({ visibility: "direct" });
    expect(c.draft.groupId).toBeNull();
    expect(c.draft.groupAudience).toBeNull();
  });
});
