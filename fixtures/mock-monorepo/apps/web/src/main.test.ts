import { expect, test } from "vitest";
import { formatDate } from "@mock/utils";

test("formatDate", () => expect(formatDate(new Date(2024, 0, 2))).toBe("2024-01-02"));
