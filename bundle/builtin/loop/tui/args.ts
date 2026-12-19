/** Arguments of `/loop <target> ...`. */
export type StartBody = { target: string; budget?: number; until?: string; while?: string };

export const usage = "Usage: /loop <target> [--budget <n>] [--until <cmd> | --while <cmd>] | /loop status | /loop stop";

/** `--until`/`--while` take the rest of the line as the shell command. */
export function parseStart(text: string): StartBody | string {
  let rest = text;
  const body: StartBody = { target: "" };
  const condition = /(?:^|\s)--(until|while)\s+(.+)$/s.exec(rest);
  if (condition) {
    body[condition[1] as "until" | "while"] = condition[2]!.trim();
    rest = rest.slice(0, condition.index);
  }
  const budget = /(?:^|\s)--budget\s+(\S+)/.exec(rest);
  if (budget) {
    const value = Number(budget[1]);
    if (!Number.isInteger(value) || value < 1) return "--budget needs a positive integer";
    body.budget = value;
    rest = rest.slice(0, budget.index) + rest.slice(budget.index + budget[0].length);
  }
  body.target = rest.trim();
  if (!body.target) return usage;
  if (/(?:^|\s)--(until|while|budget)(\s|$)/.test(body.target)) return usage;
  return body;
}
