import { beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises } from "@vue/test-utils";
import { mountWith } from "@/test/render";
import { ApiError } from "@/api/errors";
import PasswordResetPage from "./PasswordResetPage.vue";

vi.mock("@/api/accounts", () => ({
  resetPassword: vi.fn(),
}));
import { resetPassword } from "@/api/accounts";

const mockedReset = vi.mocked(resetPassword);

async function mountPage(token = "abc123") {
  const mounted = mountWith(PasswordResetPage);
  await mounted.router.push(`/auth/password-reset/${token}`);
  await flushPromises();
  return mounted;
}

async function submitPasswords(
  wrapper: Awaited<ReturnType<typeof mountPage>>["wrapper"],
  password: string,
  confirm = password,
) {
  const inputs = wrapper.findAll("input");
  await inputs[0].setValue(password);
  await inputs[1].setValue(confirm);
  await wrapper.find("form").trigger("submit");
  await flushPromises();
}

describe("PasswordResetPage", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it("posts the route token with the new password and shows success", async () => {
    mockedReset.mockResolvedValue({ reset: true });
    const { wrapper } = await mountPage("tok-xyz");

    await submitPasswords(wrapper, "correct horse");

    expect(mockedReset).toHaveBeenCalledWith("tok-xyz", "correct horse");
    expect(wrapper.text()).toContain("Your password has been reset");
    expect(wrapper.find("button").text()).toBe("Sign in");
  });

  it("does not call the API when the passwords differ", async () => {
    const { wrapper } = await mountPage();

    await submitPasswords(wrapper, "correct horse", "different horse");

    expect(mockedReset).not.toHaveBeenCalled();
    expect(wrapper.text()).toContain("Passwords do not match");
  });

  it("shows the API error for an invalid or expired token", async () => {
    mockedReset.mockRejectedValue(
      new ApiError("invalid or expired token", 422),
    );
    const { wrapper } = await mountPage();

    await submitPasswords(wrapper, "correct horse");

    expect(wrapper.find(".password-reset__error").exists()).toBe(true);
    expect(wrapper.text()).toContain("invalid or expired token");
  });
});
