import { createApi } from "@opusprojects/console";
import type { components, paths } from "./schema";

export { unwrap } from "@opusprojects/console";

export type Schemas = components["schemas"];

export const api = createApi<paths>();
