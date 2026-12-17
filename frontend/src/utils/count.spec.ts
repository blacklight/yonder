import { describe, expect, it } from "vitest";
import { compactCount } from "./count";

describe("compactCount", () => {
  it("keeps exact numbers below 10k", () => {
    expect(compactCount(0, "en")).toBe("0");
    expect(compactCount(1, "en")).toBe("1");
    expect(compactCount(9999, "en")).toBe("9999");
  });

  it("uses one decimal in thousands below 100k", () => {
    expect(compactCount(10_000, "en")).toBe("10k");
    expect(compactCount(12_345, "en")).toBe("12.3k");
    expect(compactCount(99_999, "en")).toBe("99.9k");
  });

  it("drops the decimal in thousands below 1M", () => {
    expect(compactCount(100_000, "en")).toBe("100k");
    expect(compactCount(123_456, "en")).toBe("123k");
    expect(compactCount(999_999, "en")).toBe("999k");
  });

  it("uses one decimal in millions below 100M", () => {
    expect(compactCount(1_000_000, "en")).toBe("1M");
    expect(compactCount(12_345_678, "en")).toBe("12.3M");
    expect(compactCount(99_999_999, "en")).toBe("99.9M");
  });

  it("drops the decimal in millions at and above 100M", () => {
    expect(compactCount(100_000_000, "en")).toBe("100M");
    expect(compactCount(123_456_789, "en")).toBe("123M");
  });

  it("stays in millions beyond a billion", () => {
    expect(compactCount(2_147_483_647, "en")).toBe("2,147M");
  });

  it("truncates rather than rounding up", () => {
    expect(compactCount(12_399, "en")).toBe("12.3k");
    expect(compactCount(999_999, "en")).not.toBe("1000k");
  });

  it("localises the decimal separator", () => {
    expect(compactCount(12_345, "de")).toBe("12,3k");
  });

  it("passes through non-finite input unchanged", () => {
    expect(compactCount(Number.NaN, "en")).toBe("NaN");
  });
});

describe("fullCount", () => {
  it("groups with locale separators", async () => {
    const { fullCount } = await import("./count");
    expect(fullCount(2147483647, "en")).toBe("2,147,483,647");
    expect(fullCount(999, "en")).toBe("999");
  });
});
