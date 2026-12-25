import { renderToStaticMarkup } from "react-dom/server";
import { total } from "@mock/utils";

export function Card({ title, items }: { title: string; items: { value: number }[] }) {
  return (
    <section>
      <h2>{title}</h2>
      <p>Total: {total(items)}</p>
    </section>
  );
}

export const renderCard = (title: string, items: { value: number }[]): string =>
  renderToStaticMarkup(<Card title={title} items={items} />);
