import { PROJECT_LABELS } from "@opusprojects/console";
import { api, unwrap } from "../../api/client";

export {
  projectState,
  repositoryName,
  repositoryPage,
  withoutCredentials,
} from "@opusprojects/console";

// How projects are judged and shown: the shared helpers, so a card, the
// project's page and the overview never disagree.
export { PROJECT_LABELS };

// Pulls one project now: the list's cards and the project's page share it.
export const pull = async (id: string) =>
  unwrap(
    await api.POST("/api/v1/projects/{id}/sync", {
      params: { path: { id } },
    }),
  );
