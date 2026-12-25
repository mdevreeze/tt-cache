import { expect, test } from "vitest";
import { batches, total } from "./index";

test("total", () => expect(total([{ value: 1 }, { value: 2 }])).toBe(3));
test("batches", () => expect(batches([1, 2, 3], 2)).toEqual([[1, 2], [3]]));
