import { describe, expect, it } from "vitest";
import { isSteeredUserMessage, stripSteeredUserMessage } from "./steering";

describe("steering envelope", () => {
  it("strips the envelope and instruction tail, keeping user text", () => {
    const wrapped =
      "<steered-user-message>\nplease also check the tests\n</steered-user-message>\n\n" +
      "The user sent this message while your current turn was running. " +
      "Treat it as new user input steering this turn and address it in your ongoing work.";
    expect(stripSteeredUserMessage(wrapped)).toBe("please also check the tests");
  });

  it("preserves multiline user text", () => {
    const wrapped =
      "<steered-user-message>\nline one\nline two\n</steered-user-message>\n\n…";
    expect(stripSteeredUserMessage(wrapped)).toBe("line one\nline two");
  });

  it("leaves plain content untouched", () => {
    expect(stripSteeredUserMessage("hello world")).toBe("hello world");
  });

  it("returns unterminated envelopes unchanged (never hide user text)", () => {
    const s = "<steered-user-message>\nno closing";
    expect(stripSteeredUserMessage(s)).toBe(s);
  });

  it("isSteeredUserMessage matches only the opening tag", () => {
    expect(
      isSteeredUserMessage("<steered-user-message>\nx\n</steered-user-message>"),
    ).toBe(true);
    expect(isSteeredUserMessage("hello")).toBe(false);
    expect(isSteeredUserMessage("<child-results>…</child-results>")).toBe(false);
  });
});
