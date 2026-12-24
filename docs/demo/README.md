# Demo: database results + a local CSV

Which sales region missed its target? Revenue comes from a database; targets
come from a local CSV. Join them in omni-sql without uploading the CSV to the
database. All values are fictional.

![Six steps: run a query, choose Analyze locally, copy the result into DuckDB, import a CSV, write a join, and read the combined result](../images/app/local-analysis.gif)

No database at hand? Create a **SQLite** connection to `:memory:` and use it in
step 1.

1. Run [sales.sql](sales.sql) on a development database. It only selects
   constants, so it creates no tables and changes no data.
2. Choose **Analyze locally → Copy into DuckDB…** and name the dataset
   `revenue_by_region`.
3. Click **+** beside **Local analysis** in the sidebar, pick
   [targets.csv](targets.csv) and choose **Import**. It becomes the dataset
   `targets`.
4. Create a **DuckDB** connection if you do not have one (**New connection →
   DuckDB**), then click a dataset under **Local analysis** to open a tab on it.
5. Replace the tab's SQL with [join.sql](join.sql) and press **Ctrl+Enter**.
6. Use the download button of the results to save the joined rows as CSV.

Expected result:

| region | revenue | target | gap | target_pct |
| --- | ---: | ---: | ---: | ---: |
| North | 125000 | 100000 | 25000 | 125.0 |
| West | 112000 | 100000 | 12000 | 112.0 |
| South | 84000 | 100000 | -16000 | 84.0 |

In the captures, the revenue comes from a small SQLite shop with the same totals.

## Regenerating the media

The captures in `docs/images/app/` are real app windows with fictional data,
taken with the app pointed at a temporary folder (see
[Development](../DEVELOPMENT.md#run-the-app)). After replacing any of them, run
`bash scripts/build-visuals.sh` (Windows, with ffmpeg and Chrome) to rebuild the
GIF and the social card and to update the landing page's copies. If you change
this demo, keep its steps on the website aligned (see
[website](../../website/README.md)).
