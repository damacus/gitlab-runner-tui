# GitLab Runner TUI

Terms for discovering GitLab runners and displaying their state in the dashboard.

The [runner refresh architecture](docs/runner-refresh-architecture.md) shows how these terms fit together.

## Language

### Runner

A GitLab registration that can accept CI jobs. A **Runner** can have multiple **Runner managers**.

### Runner manager

An instance of GitLab Runner associated with a **Runner** registration. The dashboard shows these instances on the Workers tab.

### Runner discovery

The listing step that determines which **Runners** are in scope for a query.

### Runner summary

Basic information about a **Runner** available from discovery, such as its ID and status.

### Runner enrichment

Additional details about a **Runner**, its **Runner managers**, or both.

### Runner refresh

A dashboard search for current **Runner** data, started by user interaction or automatic **Polling**.

### Polling

Automatic scheduling of a **Runner refresh** at the configured interval.

### Progressive results

Results delivered in stages. The dashboard can show **Runner summaries** before **Runner enrichment** arrives.

### Batch results

Results delivered together when the query completes.

### Query profile

The set of information a query requests, such as **Runner summaries**, manager observations or full **Runner enrichment**.
