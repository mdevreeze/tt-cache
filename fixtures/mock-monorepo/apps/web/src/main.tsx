import { renderCard } from "@mock/ui-lib";
import { formatDate } from "@mock/utils";

declare const __REPORT_SCHEMA__: { title: string; properties: Record<string, unknown> };

const fields = Object.keys(__REPORT_SCHEMA__.properties).join(", ");
const html = renderCard(`${__REPORT_SCHEMA__.title} (${formatDate(new Date())})`, [
  { value: fields.length },
]);
console.log(html);
