import { describe, expect, it, vi, beforeEach } from "vitest";
import { flushPromises } from "@vue/test-utils";
import { mountWith } from "@/test/render";
import { useAuthStore } from "@/stores/auth";
import { ApiError } from "@/api/errors";
import FiltersSettingsPage from "./FiltersSettingsPage.vue";

vi.mock("@/api/settings", () => ({
  addFilterKeyword: vi.fn(),
  createFilter: vi.fn(),
  deleteFilter: vi.fn(),
  deleteFilterKeyword: vi.fn(),
  listFilters: vi.fn(),
  updateFilter: vi.fn(),
  updateFilterKeyword: vi.fn(),
}));
import {
  addFilterKeyword,
  createFilter,
  deleteFilter,
  deleteFilterKeyword,
  listFilters,
  updateFilter,
  updateFilterKeyword,
} from "@/api/settings";

const mockedList = vi.mocked(listFilters);
const mockedCreate = vi.mocked(createFilter);
const mockedUpdate = vi.mocked(updateFilter);
const mockedDelete = vi.mocked(deleteFilter);
const mockedAddKeyword = vi.mocked(addFilterKeyword);
const mockedDeleteKeyword = vi.mocked(deleteFilterKeyword);
const mockedUpdateKeyword = vi.mocked(updateFilterKeyword);

const filterRows = [
  {
    id: "1",
    title: "spoilers",
    context: ["home", "public"],
    filter_action: "hide",
    expires_at: "2020-01-01T00:00:00Z",
    keywords: [
      { id: "11", keyword: "election", whole_word: true },
      { id: "12", keyword: "#spoiler", whole_word: false },
    ],
    statuses: [],
  },
  {
    id: "2",
    title: "mute topic",
    context: ["notifications"],
    filter_action: "warn",
    expires_at: null,
    keywords: [],
    statuses: [],
  },
];

async function mountPage(rows: unknown[] = filterRows) {
  mockedList.mockResolvedValue(rows as never);
  const mounted = mountWith(FiltersSettingsPage);
  await flushPromises();
  return mounted;
}

beforeEach(() => {
  vi.clearAllMocks();
  useAuthStore().setToken("tok");
});

describe("FiltersSettingsPage", () => {
  it("lists the filters with contexts, action and expiry metadata", async () => {
    const { wrapper } = await mountPage();
    const rows = wrapper.findAll(".filters__row");
    expect(rows).toHaveLength(2);
    expect(rows[0].text()).toContain("spoilers");
    expect(rows[0].text()).toContain("Hide");
    expect(rows[0].text()).toContain("Home");
    expect(rows[0].text()).toContain("Public timelines");
    // The first row is past its expires_at.
    expect(rows[0].text()).toContain("Expired");
    expect(rows[0].text()).toContain("election");
    expect(rows[1].text()).toContain("never expires");
  });

  it("shows the empty state", async () => {
    const { wrapper } = await mountPage([]);
    expect(wrapper.find(".filters__list").exists()).toBe(false);
    expect(wrapper.text()).toContain("No filters yet.");
  });

  it("renders the load error banner", async () => {
    mockedList.mockRejectedValue(new ApiError("boom", 500));
    const mounted = mountWith(FiltersSettingsPage);
    await flushPromises();
    const alert = mounted.wrapper.get(".filters__error");
    expect(alert.text()).toBe("boom");
  });

  it("creates a filter without expires_in when never is selected", async () => {
    mockedCreate.mockResolvedValue({
      id: "9",
      title: "new",
      context: ["home"],
      filter_action: "warn",
      expires_at: null,
      keywords: [],
      statuses: [],
    } as never);
    const { wrapper } = await mountPage();

    const form = wrapper.get("form.filters__form");
    await form.get("input[type='text']").setValue("new");
    await form
      .findAll("input[type='checkbox']")
      .find((c) => (c.element as HTMLInputElement).value === "home")!
      .setValue(true);
    await form.trigger("submit");
    await flushPromises();

    expect(mockedCreate).toHaveBeenCalledWith({
      title: "new",
      context: ["home"],
      filter_action: "warn",
    });
    expect(mockedCreate.mock.calls[0][0]).not.toHaveProperty("expires_in");
    expect(wrapper.findAll(".filters__row")).toHaveLength(3);
  });

  it("sends expires_in seconds for a timed create", async () => {
    mockedCreate.mockResolvedValue({
      id: "9",
      title: "new",
      context: ["home"],
      filter_action: "warn",
      expires_at: null,
      keywords: [],
      statuses: [],
    } as never);
    const { wrapper } = await mountPage();

    const form = wrapper.get("form.filters__form");
    await form.get("input[type='text']").setValue("new");
    await form
      .findAll("input[type='checkbox']")
      .find((c) => (c.element as HTMLInputElement).value === "home")!
      .setValue(true);
    // The expiry select is the second one (after the action select).
    await form.findAll("select").at(-1)!.setValue(604800);
    await form.trigger("submit");
    await flushPromises();

    expect(mockedCreate).toHaveBeenCalledWith({
      title: "new",
      context: ["home"],
      filter_action: "warn",
      expires_in: 604800,
    });
  });

  it("validates the create form client-side", async () => {
    const { wrapper } = await mountPage();
    await wrapper.get("form.filters__form").trigger("submit");
    await flushPromises();
    expect(mockedCreate).not.toHaveBeenCalled();
    expect(wrapper.get("form.filters__form .filters__error").text()).toContain(
      "title",
    );
  });

  it("edits a filter and clears the expiry with expires_in 0", async () => {
    mockedUpdate.mockResolvedValue(filterRows[1] as never);
    const { wrapper } = await mountPage();

    await wrapper
      .findAll(".filters__actions .button, .filters__actions button")
      .at(0)!
      .trigger("click");
    await flushPromises();

    const editForm = wrapper.get("form.filters__edit");
    await editForm.get("input[type='text']").setValue("renamed");
    // "Never" is the option right after the "keep" entry.
    const expiry = editForm.findAll("select").at(-1)!;
    await expiry.setValue("");
    await editForm.trigger("submit");
    await flushPromises();

    expect(mockedUpdate).toHaveBeenCalledWith("1", {
      title: "renamed",
      expires_in: 0,
    });
  });

  it("arms delete and removes the filter on confirm", async () => {
    mockedDelete.mockResolvedValue(undefined as never);
    const { wrapper } = await mountPage();

    const actions = wrapper.findAll(".filters__actions").at(0)!;
    const buttons = actions.findAll("button");
    // First click only arms the row.
    await buttons.at(-1)!.trigger("click");
    expect(mockedDelete).not.toHaveBeenCalled();
    expect(actions.text()).toContain("Confirm delete?");

    await actions.get(".danger, [class*='danger']").trigger("click");
    await flushPromises();
    expect(mockedDelete).toHaveBeenCalledWith("1");
    expect(wrapper.findAll(".filters__row")).toHaveLength(1);
  });

  it("adds a keyword with the whole-word flag", async () => {
    mockedAddKeyword.mockResolvedValue({
      id: "13",
      keyword: "manganiello",
      whole_word: true,
    } as never);
    const { wrapper } = await mountPage();

    const row = wrapper.findAll(".filters__row").at(0)!;
    const kwForm = row.get("form.filters__kw-form");
    await kwForm.get("input[type='text']").setValue("manganiello");
    await kwForm.trigger("submit");
    await flushPromises();

    expect(mockedAddKeyword).toHaveBeenCalledWith("1", "manganiello", true);
    expect(row.text()).toContain("manganiello");
  });

  it("removes a keyword", async () => {
    mockedDeleteKeyword.mockResolvedValue(undefined as never);
    const { wrapper } = await mountPage();

    const row = wrapper.findAll(".filters__row").at(0)!;
    await row.get(".filters__kw-remove").trigger("click");
    await flushPromises();

    expect(mockedDeleteKeyword).toHaveBeenCalledWith("11");
    expect(row.text()).not.toContain("election");
  });

  it("toggles whole word through the keyword update endpoint", async () => {
    mockedUpdateKeyword.mockResolvedValue({
      id: "11",
      keyword: "election",
      whole_word: false,
    } as never);
    const { wrapper } = await mountPage();

    const row = wrapper.findAll(".filters__row").at(0)!;
    await row.get(".filters__kw-toggle").trigger("click");
    await flushPromises();

    expect(mockedUpdateKeyword).toHaveBeenCalledWith("11", false);
  });

  it("surfaces a rejected mutation inline", async () => {
    mockedDeleteKeyword.mockRejectedValue(
      new Error("at most 100 keywords per filter"),
    );
    const { wrapper } = await mountPage();

    const row = wrapper.findAll(".filters__row").at(0)!;
    await row.get(".filters__kw-remove").trigger("click");
    await flushPromises();

    expect(row.get(".filters__error").text()).toContain(
      "at most 100 keywords per filter",
    );
    // The keyword stays in the list.
    expect(row.text()).toContain("election");
  });
});
