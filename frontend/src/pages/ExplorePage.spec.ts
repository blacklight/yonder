import { describe, expect, it } from "vitest";
import { defineComponent } from "vue";
import { flushPromises } from "@vue/test-utils";
import { mountWith } from "@/test/render";
import ExplorePage from "./ExplorePage.vue";

const TimelineStub = defineComponent({
  props: {
    timeline: { type: String, required: true },
    stream: { type: String, required: false },
    emptyKey: { type: String, required: false },
  },
  template: `<div class="timeline-stub">{{ timeline }}|{{ stream }}|{{ emptyKey }}</div>`,
});

function mountExplore() {
  return mountWith(ExplorePage, {
    global: { stubs: { TimelinePage: TimelineStub } },
  });
}

describe("ExplorePage", () => {
  it("defaults to the trending posts timeline", () => {
    const { wrapper } = mountExplore();
    expect(wrapper.get(".timeline-stub").text()).toBe("trending||trending");
    expect(wrapper.get("[aria-pressed='true']").text()).toBe("Trending posts");
  });

  it("keeps the federated timeline as a second Explore tab", async () => {
    const { wrapper } = mountExplore();
    await wrapper.findAll(".tabs button")[1].trigger("click");
    await flushPromises();
    expect(wrapper.get(".timeline-stub").text()).toBe("public|public|explore");
  });
});
