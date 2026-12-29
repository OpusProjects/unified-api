import { Link } from "react-router";
import {
  formatCount,
  ListName,
  ListSoft,
  ListTable,
  ListTag,
  LiveAge,
  type ListColumn,
} from "@opusprojects/ui";
import { HealthPill, cachedHealth } from "@opusprojects/console";
import { useSources } from "../api/queries";
import { healthWord } from "./healthWord";

// A set of sources by name, each with its health, size and data age, and a
// link to its own page: an endpoint's inputs, a project's users. Ids the
// caller may not read (or that are not configured) still get a row, so the
// list says how many there are rather than quietly shrinking.
// The tag's explanation, on hover and keyboard focus alike.
const LIMIT_HINT =
  "Only the hosts this source lists are in the output; the other sources add their variables and groups to them.";

export function SourceTable({
  ids,
  empty,
  limitedBy,
  brief = false,
}: {
  ids: string[];
  empty: string;
  // Only the source and its state: where size and data age say nothing about
  // the page's subject (a credential is used or not, whatever the hosts).
  brief?: boolean;
  // An endpoint's limit.by_hosts_from_inventory: that source decides which
  // hosts the output holds at all, so it is marked and listed first.
  limitedBy?: string | null;
}) {
  const sources = useSources((s) => ids.includes(s.source_id));
  const byId = new Map(sources.rows.map((row) => [row.summary.source_id, row]));
  const ordered = [...ids].sort((a, b) =>
    a === limitedBy ? -1 : b === limitedBy ? 1 : a.localeCompare(b),
  );
  type Row = { id: string; row: ReturnType<typeof byId.get> };
  const rows: Row[] = ordered.map((id) => ({ id, row: byId.get(id) }));

  const columns: ListColumn<Row>[] = [
    {
      key: "source",
      label: "Source",
      sort: ({ id, row }) => row?.detail?.name ?? id,
      filter: "text",
      // The id under the name too.
      filterBy: ({ id, row }) => `${row?.detail?.name ?? ""} ${id}`,
      role: "name",
      title: ({ id }) => id,
      render: ({ id, row }) => (
        <ListName
          name={row?.detail?.name ?? id}
          link={
            row?.summary
              ? (className, children) => (
                  <Link
                    to={`/sources/${encodeURIComponent(id)}`}
                    className={className}
                  >
                    {children}
                  </Link>
                )
              : undefined
          }
          tag={
            id === limitedBy && (
              <ListTag label="limits hosts" hint={LIMIT_HINT} />
            )
          }
          id={id}
        />
      ),
    },
    {
      key: "hosts",
      label: "Hosts",
      sort: ({ row }) => row?.summary?.total_hosts,
      numeric: true,
      render: ({ row }) =>
        row?.summary?.total_hosts != null
          ? formatCount(row.summary.total_hosts)
          : "–",
    },
    // From the source's detail: the list does not count groups.
    {
      key: "groups",
      label: "Groups",
      sort: ({ row }) => row?.detail?.total_groups,
      numeric: true,
      render: ({ row }) =>
        row?.detail?.total_groups != null
          ? formatCount(row.detail.total_groups)
          : "–",
    },
    {
      key: "age",
      label: "Data from",
      // An age: the greater, the older.
      sort: ({ row }) =>
        row?.summary?.age_seconds != null ? -row.summary.age_seconds : null,
      time: true,
      render: ({ row }) =>
        row?.summary?.age_seconds != null ? (
          <LiveAge
            seconds={row.summary.age_seconds}
            at={sources.dataUpdatedAt}
          />
        ) : (
          "–"
        ),
    },
    {
      key: "state",
      label: "State",
      sort: ({ row }) =>
        row?.summary
          ? healthWord(
              cachedHealth(
                row.summary.cached,
                row.summary.is_fresh,
                row.summary.sync_health,
              ),
            )
          : "Not visible",
      filter: "choice",
      role: "state",
      render: ({ row }) =>
        row?.summary ? (
          <HealthPill
            state={cachedHealth(
              row.summary.cached,
              row.summary.is_fresh,
              row.summary.sync_health,
            )}
          />
        ) : (
          <ListSoft>{sources.isPending ? "…" : "Not visible"}</ListSoft>
        ),
    },
  ];

  return (
    <ListTable
      columns={
        brief
          ? columns.filter((c) => c.role === "name" || c.role === "state")
          : columns
      }
      rows={rows}
      rowKey={(r) => r.id}
      empty={empty}
      noun="sources"
    />
  );
}
