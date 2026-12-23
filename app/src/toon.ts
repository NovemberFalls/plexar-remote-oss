// TOON (https://toonformat.dev): the same data as JSON, shorter and easier to read. Lists of similar things become tables.

const plain = (v: unknown) => v === null || typeof v !== "object";
const quoted = /^$|^\s|\s$|^(true|false|null)$|^-|^\d+(\.\d+)?(e[+-]?\d+)?$|[:,"\\[\]{}\x00-\x1f]/i;
const value = (v: unknown) => (typeof v !== "string" ? String(v ?? null) : quoted.test(v) ? JSON.stringify(v) : v);
const name = (k: string) => (/^[a-z_][\w.]*$/i.test(k) ? k : JSON.stringify(k));

function field(key: string, v: unknown, pad: string): string[] {
  if (Array.isArray(v)) return list(key, v, pad);
  if (plain(v)) return [`${pad}${key}: ${value(v)}`];
  return [`${pad}${key}:`, ...fields(v as object, `${pad}  `)];
}
const fields = (v: object, pad: string) => Object.entries(v).flatMap(([k, x]) => field(name(k), x, pad));

function list(key: string, all: unknown[], pad: string): string[] {
  const head = `${pad}${key}[${all.length}]`;
  if (all.every(plain)) return [`${head}:${all.length ? " " : ""}${all.map(value).join(",")}`];
  const columns = plain(all[0]) || Array.isArray(all[0]) ? [] : Object.keys(all[0] as object);
  const same = (x: unknown) => !plain(x) && !Array.isArray(x) && Object.keys(x as object).length === columns.length
    && columns.every((c) => Object.hasOwn(x as object, c) && plain((x as Record<string, unknown>)[c]));
  if (columns.length && all.every(same)) {
    return [`${head}{${columns.map(name).join(",")}}:`, ...all.map((x) => `${pad}  ${columns.map((c) => value((x as Record<string, unknown>)[c])).join(",")}`)];
  }
  const items = all.flatMap((x) => {
    if (plain(x)) return [`${pad}  - ${value(x)}`];
    const lines = Array.isArray(x) ? list("", x, `${pad}    `) : fields(x as object, `${pad}    `);
    return lines.length ? [`${pad}  - ${lines[0].trimStart()}`, ...lines.slice(1)] : [`${pad}  -`];
  });
  return [`${head}:`, ...items];
}

export function toon(v: unknown): string {
  return (Array.isArray(v) ? list("", v, "") : plain(v) ? [value(v)] : fields(v as object, "")).join("\n");
}
