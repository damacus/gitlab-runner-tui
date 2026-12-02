# Runner refresh architecture

See the [glossary](../GLOSSARY.md) for definitions.

```mermaid
flowchart TD
    accTitle: Runner refresh architecture
    accDescr: User actions and automatic polling start a dashboard refresh. The refresh module calls Conductor. Discovery provides runner summaries, and the query profile determines which extra details to fetch. Results return to the dashboard progressively on Runners or as a batch on other tabs.
    User["User action"] --> App["Dashboard"]
    Polling["Automatic polling"] --> App
    App -->|Starts a search| Refresh["Runner refresh"]
    Refresh -->|Requests matching runners| Conductor["Conductor"]
    Conductor --> Discovery["Runner discovery"]
    Discovery --> Summary["Runner summaries"]
    Conductor --> Profile["Query profile"]
    Profile -->|When more detail is needed| Enrichment["Runner enrichment"]
    Enrichment -->|Adds details to| Runner["Runner"]
    Runner -->|Can have many| Manager["Runner manager"]
    Enrichment -->|Can include| Manager
    Summary --> Progressive["Progressive results"]
    Enrichment --> Progressive
    Conductor -->|Completed query| Batch["Batch results"]
    Progressive -->|Runners tab| Refresh
    Batch -->|Other query-backed tabs| Refresh
    Refresh -->|Accepted updates on timer ticks| App
```

1. **The dashboard decides when to refresh.** User actions such as pressing `r` or switching tabs can start a search. When polling is enabled and due, the dashboard can also start one on a timer tick.
2. **Conductor decides which data to request.** Discovery lists in-scope runners and yields summaries with basic information such as ID and status. The query profile and filters determine which details about runners or their managers are needed. A runner can have multiple managers, which the dashboard shows on the Workers tab.
3. **The refresh module manages delivery.** The Runners tab can show summaries before enrichment finishes. Other query-backed tabs receive their results together. The module cancels superseded work, accepts updates for the current search and saves reusable details after successful completion. A connection or discovery change clears those saved details.
4. **The dashboard applies accepted updates on timer ticks.** It draws the rows and maintains selection. On the Runners tab, an enrichment failure leaves partial rows visible alongside the error.
