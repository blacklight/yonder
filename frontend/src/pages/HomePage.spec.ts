import { describe, expect, it, beforeEach } from "vitest";
import { defineComponent } from "vue";
import { mountWith } from "@/test/render";
import { useAuthStore } from "@/stores/auth";
import HomePage from "./HomePage.vue";

const TimelineStub = defineComponent({
  props: {
    timeline: { type: String, required: true },
    stream: { type: String, required: false },
    emptyKey: { type: String, required: false },
  },
  template: `<div class="timeline-stub">{{ timeline }}|{{ stream }}|{{ emptyKey }}</div>`,
});

function mountHome() {
  return mountWith(HomePage, {
    global: { stubs: { TimelinePage: TimelineStub } },
  });
}

describe("HomePage", () => {
  beforeEach(() => useAuthStore().setToken(null));

  it("shows trending posts to anonymous visitors", () => {
    const { wrapper } = mountHome();
    expect(wrapper.get(".timeline-stub").text()).toBe("trending||trending");
    expect(wrapper.text()).toContain(
      "Trending posts from across the fediverse.",
    );
  });

  it("shows the home timeline to signed-in users", () => {
    useAuthStore().setToken("token");
    const { wrapper } = mountHome();
    expect(wrapper.get(".timeline-stub").text()).toBe("home|user|home");
    expect(wrapper.find(".home__intro").exists()).toBe(false);
  });
});
