import { HEALTH_LABEL, type HealthState } from "@opusprojects/console";

// What the pill of a state says, for a table that orders and filters its rows
// by it: the page's own word when it has one, as HealthPill does.
export const healthWord = (
  state: HealthState,
  labels?: Partial<Record<HealthState, string>>,
) => labels?.[state] ?? HEALTH_LABEL[state];
