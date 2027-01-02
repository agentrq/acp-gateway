import { describe, expect, it } from "vitest";
import { hidingAddress, shownAddress, withoutAddress } from "../address.js";

describe("shownAddress", () => {
  it.each([
    ["https://w.example:8443/mcp", "https://w.example:8443/mcp"],
    ["https://me:pw@w.example/mcp?token=secret#x", "https://w.example/mcp"],
    ["htps://me:pw@w.example/mcp?token=secret", "htps://w.example/mcp"],
    ["w.example/mcp?token=secret\nmore", "w.example/mcp"],
    ["no url", "no url"],
    ["", ""],
  ])("shows %j as %j", (url, shown) => {
    expect(shownAddress(url)).toBe(shown);
  });

  it.each([
    "https://w.example/a@b",
    "https://me:123#w@w.example/mcp",
    "https://me:12/3@w.example",
    "https://to?ken@w.example",
    "mailto:me",
    "https://me:p/w@w.example", "https://me:p#w@w.example", "https://me:p?w@w.example", "me:pw@w.example", "//me:pw@w.example",
  ])(
    "does not guess what of %j may be shown",
    (url) => {
      expect(shownAddress(url)).toBe("the configured address");
    },
  );
});

it("withoutAddress shows the address in a reason as it may be shown", () => {
  const reason = "Failed to parse https://me:pw@w.example?a=b or https://me:pw@w.example/?a=b";
  expect(withoutAddress(reason, "https://me:pw@w.example?a=b")).toBe("Failed to parse https://w.example/ or https://w.example/");
  // Not a pattern of String.replace's.
  expect(withoutAddress("No https://me:pw@h/$&", "https://me:pw@h/$&")).toBe("No https://h/$&");
  expect(withoutAddress("Failed to parse URL from w.example?token=secret", "w.example?token=secret")).toBe(
    "Failed to parse URL from w.example",
  );
});

it("hidingAddress leaves an error alone that does not quote the address", () => {
  const err = new Error("fetch failed");
  expect(hidingAddress(err, "https://w.example")).toBe(err);
  expect(hidingAddress("no https://me:pw@w.example/", "https://me:pw@w.example/")).toEqual(new Error("no https://w.example/"));
});
