import { afterEach, describe, expect, it } from "vitest";
import { flushPromises } from "@vue/test-utils";
import { mountWith } from "@/test/render";
import StatusMedia from "./StatusMedia.vue";
import type { MediaAttachment } from "@/api/entities";

function attachment(over: Partial<MediaAttachment> = {}): MediaAttachment {
  return {
    id: "1",
    type: "image",
    url: "https://x.test/full.png",
    preview_url: "https://x.test/preview.png",
    remote_url: null,
    description: null,
    blurhash: null,
    ...over,
  } as MediaAttachment;
}

describe("StatusMedia", () => {
  afterEach(() => {
    document.body.innerHTML = "";
    document.body.style.overflow = "";
  });

  it("renders thumbnails as buttons that open the media modal", async () => {
    const { wrapper } = mountWith(StatusMedia, {
      props: { media: [attachment()], sensitive: false },
    });
    const btn = wrapper.get(".status-media__img-btn");
    expect(btn.get("img").attributes("src")).toBe("https://x.test/preview.png");
    await btn.trigger("click");
    const modal = document.querySelector("[data-testid='media-modal']");
    expect(modal).toBeTruthy();
    const img = modal!.querySelector<HTMLImageElement>(".media-modal__img")!;
    expect(img.src).toBe("https://x.test/full.png");
  });

  it("closes the modal on Escape and restores body scroll", async () => {
    const { wrapper } = mountWith(StatusMedia, {
      props: { media: [attachment()], sensitive: false },
    });
    await wrapper.get(".status-media__img-btn").trigger("click");
    expect(document.body.style.overflow).toBe("hidden");
    document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
    await flushPromises();
    expect(document.querySelector("[data-testid='media-modal']")).toBeNull();
    expect(document.body.style.overflow).toBe("");
  });

  it("hides formula images already rendered inline in the post body", () => {
    const media = [
      attachment({ id: "1" }),
      attachment({
        id: "2",
        yonder: { math_source: "inline:x^2" },
      } as Partial<MediaAttachment>),
    ];
    const { wrapper } = mountWith(StatusMedia, {
      props: { media, sensitive: false },
    });
    expect(wrapper.findAll(".status-media__item")).toHaveLength(1);
  });

  it("renders nothing when every attachment is an inline formula", () => {
    const { wrapper } = mountWith(StatusMedia, {
      props: {
        media: [
          attachment({
            id: "1",
            yonder: { math_source: "display:y^2" },
          } as Partial<MediaAttachment>),
        ],
        sensitive: false,
      },
    });
    expect(wrapper.find(".status-media").exists()).toBe(false);
  });

  it("navigates between attachments with arrows and keyboard", async () => {
    const media = [
      attachment({ id: "1", url: "https://x.test/1.png" }),
      attachment({ id: "2", url: "https://x.test/2.png" }),
    ];
    const { wrapper } = mountWith(StatusMedia, {
      props: { media, sensitive: false },
    });
    await wrapper.get(".status-media__img-btn").trigger("click");
    document.querySelector<HTMLElement>("[data-testid='media-next']")!.click();
    await flushPromises();
    expect(
      document
        .querySelector<HTMLImageElement>(".media-modal__img")!
        .getAttribute("src"),
    ).toBe("https://x.test/2.png");
    // Wraps around backwards to the first attachment.
    document.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowLeft" }));
    await flushPromises();
    expect(
      document
        .querySelector<HTMLImageElement>(".media-modal__img")!
        .getAttribute("src"),
    ).toBe("https://x.test/1.png");
  });

  it("shows the alt text caption in the modal", async () => {
    const { wrapper } = mountWith(StatusMedia, {
      props: {
        media: [attachment({ description: "a red fox" })],
        sensitive: false,
      },
    });
    await wrapper.get(".status-media__img-btn").trigger("click");
    expect(document.querySelector(".media-modal__caption")?.textContent).toBe(
      "a red fox",
    );
  });

  it("moves the alt badge off the video controls", async () => {
    const { wrapper } = mountWith(StatusMedia, {
      props: {
        media: [
          attachment({ type: "video", description: "a clip" }),
          attachment({ type: "audio", description: "a track", id: "2" }),
          attachment({ description: "a pic", id: "3" }),
        ],
        sensitive: false,
      },
    });
    const badges = wrapper.findAll(".status-media__alt");
    expect(badges).toHaveLength(3);
    expect(badges[0].classes()).toContain("status-media__alt--top");
    expect(badges[1].classes()).toContain("status-media__alt--below");
    expect(badges[2].classes()).not.toContain("status-media__alt--top");
    expect(badges[2].classes()).not.toContain("status-media__alt--below");
    await badges[0].trigger("click");
    await flushPromises();
    expect(document.body.textContent).toContain("a clip");
  });

  it("renders no href for non-http(s) media links", () => {
    const { wrapper } = mountWith(StatusMedia, {
      props: {
        media: [attachment({ type: "document", url: "javascript:alert(1)" })],
        sensitive: false,
      },
    });
    const link = wrapper.get(".status-media__item a");
    expect(link.attributes("href")).toBeUndefined();
  });

  it("keeps media hidden behind the sensitive cover", () => {
    const { wrapper } = mountWith(StatusMedia, {
      props: { media: [attachment()], sensitive: true },
    });
    expect(wrapper.find(".status-media__img-btn").exists()).toBe(false);
    expect(wrapper.find("[data-testid='sensitive-cover']").exists()).toBe(true);
  });

  it("sizes portrait media by its own aspect ratio", () => {
    const { wrapper } = mountWith(StatusMedia, {
      props: {
        media: [
          attachment({
            meta: { original: { width: 1080, height: 1920, aspect: 0.5625 } },
          }),
          attachment({
            id: "2",
            meta: { original: { width: 1920, height: 1080, aspect: 1.7778 } },
          }),
        ],
        sensitive: false,
      },
    });
    const imgs = wrapper.findAll(".status-media__img");
    expect(imgs[0].classes()).toContain("status-media__img--portrait");
    expect(imgs[0].attributes("style")).toContain("--media-ratio");
    expect(imgs[1].classes()).not.toContain("status-media__img--portrait");
  });

  it("learns the ratio of meta-less images when they load", async () => {
    const { wrapper } = mountWith(StatusMedia, {
      props: { media: [attachment({ preview_url: null })], sensitive: false },
    });
    const img = wrapper.get("img");
    expect(img.classes()).not.toContain("status-media__img--portrait");
    Object.defineProperty(img.element, "naturalWidth", { value: 720 });
    Object.defineProperty(img.element, "naturalHeight", { value: 1280 });
    await img.trigger("load");
    expect(img.classes()).toContain("status-media__img--portrait");
  });

  it("applies the portrait ratio once the video metadata loads", async () => {
    const { wrapper } = mountWith(StatusMedia, {
      props: { media: [attachment({ type: "video" })], sensitive: false },
    });
    const video = wrapper.get("video");
    expect(video.classes()).not.toContain("status-media__img--portrait");
    Object.defineProperty(video.element, "videoWidth", { value: 1080 });
    Object.defineProperty(video.element, "videoHeight", { value: 1920 });
    await video.trigger("loadedmetadata");
    expect(video.classes()).toContain("status-media__img--portrait");
    expect(video.attributes("style")).toContain("--media-ratio");
  });
});
