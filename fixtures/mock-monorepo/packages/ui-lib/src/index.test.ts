import { expect, test } from "vitest";
import { renderCard } from "./index";

test("renders total", () => expect(renderCard("t", [{ value: 4 }, { value: 5 }])).toContain("Total: 9"));
