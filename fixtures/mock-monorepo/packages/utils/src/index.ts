import { format } from "date-fns";
import { chunk, sumBy } from "lodash-es";

export const formatDate = (d: Date): string => format(d, "yyyy-MM-dd");
export const total = (xs: { value: number }[]): number => sumBy(xs, "value");
export const batches = <T,>(xs: T[], n: number): T[][] => chunk(xs, n);
