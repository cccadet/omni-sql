import { assert, beforeEach, onTestFinished, test, vi } from "vitest";
import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { useState } from "react";
import type { ConnectionConfig } from "@omni-sql/ts-types";
import { ConnectionDialog } from "./ConnectionDialog";
import { LanguageProvider } from "../i18n";
import { backend } from "../lib/backend";
import { listAnalysisS3 } from "../lib/analysis";
import { ENVIRONMENTS_KEY, resetEnvironmentsCache } from "../lib/environments";

const renderWithLanguage = (ui: React.ReactElement) => render(<LanguageProvider>{ui}</LanguageProvider>);

vi.mock("../lib/backend", () => ({ backend: { call: vi.fn() } }));
vi.mock("../lib/analysis", () => ({ listAnalysisS3: vi.fn() }));
vi.mock("../lib/file-io", () => ({ pickJarPath: vi.fn() }));

const TYPE_LABELS: Record<string, string> = { postgres: "PostgreSQL", s3: "S3", mongodb: "MongoDB" };
const pickType = (value: string) => fireEvent.click(screen.getByRole("radio", { name: TYPE_LABELS[value] }));

const close = vi.fn();
const saved = vi.fn();

test("saves and restores an explicit environment without dropping SSL", async () => {
  vi.mocked(backend.call).mockResolvedValue({ connectionId: "saved-pg" });
  renderWithLanguage(<ConnectionDialog open editing={{ id: "saved-pg", label: "Warehouse", dialect: "postgres", endpoint: "localhost:5432/test", user: "u", options: { ssl: "require", environment: "staging" } }} onClose={close} onSaved={saved} />);
  const environment = screen.getByRole("radiogroup", { name: "Environment" });
  assert.equal(within(environment).getByRole("radio", { name: "Staging" }).getAttribute("aria-checked"), "true");
  fireEvent.click(within(environment).getByRole("radio", { name: "Production" }));
  fireEvent.click(screen.getByRole("button", { name: "Save connection" }));
  await waitFor(() => assert.equal(saved.mock.calls.length, 1));
  const add = vi.mocked(backend.call).mock.calls.find(([method]) => method === "connection.add");
  assert.deepEqual((add![1] as { config: ConnectionConfig }).config.options, { ssl: "require", environment: "production" });
});

test("SQL Server connections can trust a self-signed certificate and keep the setting on edit", async () => {
  vi.mocked(backend.call).mockReset().mockResolvedValue({ connectionId: "saved-ms" });
  const editing: ConnectionConfig = { id: "saved-ms", label: "BI", dialect: "sqlserver", endpoint: "bi.local:1433/master", user: "u", options: { environment: "staging" } };
  const { unmount } = renderWithLanguage(<ConnectionDialog open editing={editing} onClose={close} onSaved={saved} />);
  assert.equal(screen.queryByRole("checkbox", { name: "SSL require" }), null);
  assert.equal((screen.getByRole("checkbox", { name: "Encrypt connection" }) as HTMLInputElement).checked, true);
  fireEvent.click(screen.getByRole("checkbox", { name: "Trust server certificate (self-signed)" }));
  fireEvent.click(screen.getByRole("button", { name: "Save connection" }));
  await waitFor(() => assert.ok(vi.mocked(backend.call).mock.calls.some(([method]) => method === "connection.add")));
  const add = vi.mocked(backend.call).mock.calls.find(([method]) => method === "connection.add");
  const options = (add![1] as { config: ConnectionConfig }).config.options;
  assert.deepEqual(options, { trustServerCertificate: true, environment: "staging" });
  unmount();

  renderWithLanguage(<ConnectionDialog open editing={{ ...editing, options }} onClose={close} onSaved={saved} />);
  assert.equal((screen.getByRole("checkbox", { name: "Trust server certificate (self-signed)" }) as HTMLInputElement).checked, true);
});

test("edits the environment list from the connection dialog and saves a custom environment", async () => {
  localStorage.removeItem(ENVIRONMENTS_KEY);
  resetEnvironmentsCache();
  onTestFinished(() => { localStorage.removeItem(ENVIRONMENTS_KEY); resetEnvironmentsCache(); });
  vi.mocked(backend.call).mockReset().mockResolvedValue({ connectionId: "saved-pg" });
  renderWithLanguage(<ConnectionDialog open editing={{ id: "saved-pg", label: "Warehouse", dialect: "postgres", endpoint: "localhost:5432/test", user: "u", options: { environment: "staging" } }} onClose={close} onSaved={saved} />);

  fireEvent.click(screen.getByRole("button", { name: "Environments…" }));
  const dialog = await screen.findByRole("dialog", { name: "Environments" });
  const names = () => within(dialog).getAllByRole("textbox", { name: "Environment name" }) as HTMLInputElement[];
  fireEvent.change(names()[2]!, { target: { value: "Prod" } });
  fireEvent.click(within(dialog).getByRole("button", { name: "Remove environment Staging" }));
  fireEvent.click(within(dialog).getByRole("button", { name: "New environment" }));
  fireEvent.click(within(dialog).getByRole("button", { name: "Save" }));
  assert.ok(within(dialog).getByRole("alert").textContent?.includes("needs a name"));
  fireEvent.change(names()[2]!, { target: { value: "QA" } });
  fireEvent.click(within(dialog).getByRole("button", { name: "Save" }));
  await waitFor(() => assert.equal(screen.queryByRole("dialog", { name: "Environments" }), null));

  const environment = screen.getByRole("radiogroup", { name: "Environment" });
  assert.deepEqual(within(environment).getAllByRole("radio").map((radio) => radio.textContent), ["Not specified", "Development", "Prod", "QA"]);
  // The removed Staging environment no longer applies to this connection.
  assert.equal(within(environment).getByRole("radio", { name: "Not specified" }).getAttribute("aria-checked"), "true");
  fireEvent.click(within(environment).getByRole("radio", { name: "QA" }));
  fireEvent.click(screen.getByRole("button", { name: "Save connection" }));
  await waitFor(() => assert.ok(vi.mocked(backend.call).mock.calls.some(([method]) => method === "connection.add")));
  const add = vi.mocked(backend.call).mock.calls.find(([method]) => method === "connection.add");
  const savedEnvironment = (add![1] as { config: ConnectionConfig }).config.options?.environment;
  assert.match(String(savedEnvironment), /^env-/);
  assert.deepEqual(JSON.parse(localStorage.getItem(ENVIRONMENTS_KEY)!), [
    { id: "development", color: "green" },
    { id: "production", name: "Prod", color: "red" },
    { id: savedEnvironment, name: "QA", color: "yellow" },
  ]);
});

test("MCP access defaults to read-only and saves an explicit choice", async () => {
  vi.mocked(backend.call).mockResolvedValue({ connectionId: "saved-pg" });
  const legacy: ConnectionConfig = { id: "saved-pg", label: "Warehouse", dialect: "postgres", endpoint: "localhost:5432/test", user: "u", options: { ssl: "require" } };
  const access = () => screen.getByRole("radiogroup", { name: "MCP access" });
  const configs = () => vi.mocked(backend.call).mock.calls.filter(([method]) => method === "connection.add").map(([, params]) => (params as { config: ConnectionConfig }).config);
  // [stored before, option clicked, options saved]; a legacy connection without the setting is read-only.
  for (const [before, label, options] of [
    [undefined, null, { ssl: "require" }],
    [undefined, "Off", { ssl: "require", mcpAccess: "off" }],
    ["off", "Read and write", { ssl: "require", mcpAccess: "write" }],
    ["write", "Read-only", { ssl: "require" }],
  ] as const) {
    const editing = { ...legacy, options: { ssl: "require", ...(before ? { mcpAccess: before } : {}) } };
    const view = renderWithLanguage(<ConnectionDialog open editing={editing} onClose={close} onSaved={saved} />);
    const shown = { off: "Off", read: "Read-only", write: "Read and write" }[before ?? "read"];
    assert.equal(within(access()).getByRole("radio", { name: shown }).getAttribute("aria-checked"), "true");
    if (label) fireEvent.click(within(access()).getByRole("radio", { name: label }));
    const count = configs().length;
    fireEvent.click(screen.getByRole("button", { name: "Save connection" }));
    await waitFor(() => assert.equal(configs().length, count + 1));
    assert.deepEqual(configs().at(-1)?.options, options);
    view.unmount();
  }
});

beforeEach(() => {
  vi.mocked(backend.call).mockReset();
  vi.mocked(backend.call).mockImplementation(async (method) => method === "connection.list" ? { configs: [] } : undefined);
  close.mockReset();
  saved.mockReset();
  vi.mocked(listAnalysisS3).mockReset();
});

test("keeps SQL and S3 credentials separate when switching types", async () => {
  vi.mocked(backend.call).mockImplementation(async (method) => method === "connection.list"
    ? { configs: [] } : { connectionId: "s3-new" });
  renderWithLanguage(<ConnectionDialog open onClose={close} onSaved={saved} />);
  pickType("postgres");
  fireEvent.change(screen.getByRole("textbox", { name: "User" }), { target: { value: "reporter" } });
  fireEvent.change(screen.getByLabelText("Password"), { target: { value: "sql-secret" } });
  pickType("s3");
  assert.equal((screen.getByLabelText("Access Key ID") as HTMLInputElement).value, "");
  assert.equal((screen.getByLabelText("Secret Access Key") as HTMLInputElement).value, "");
  fireEvent.change(screen.getByLabelText("Access Key ID"), { target: { value: "s3-key" } });
  fireEvent.change(screen.getByLabelText("Secret Access Key"), { target: { value: "s3-secret" } });
  pickType("postgres");
  assert.equal((screen.getByLabelText("User") as HTMLInputElement).value, "reporter");
  assert.equal((screen.getByLabelText("Password") as HTMLInputElement).value, "sql-secret");
  pickType("s3");
  fireEvent.change(screen.getByPlaceholderText("My connection"), { target: { value: "Lake" } });
  fireEvent.click(screen.getByRole("button", { name: "Save connection" }));
  await waitFor(() => assert.equal(saved.mock.calls.length, 1));
  const add = vi.mocked(backend.call).mock.calls.find(([method]) => method === "connection.add");
  const params = add![1] as { config: ConnectionConfig; password: string };
  assert.equal(params.config.user, "s3-key");
  assert.equal(params.password, "s3-secret");
});

test("registers multiple S3 buckets without choosing a format", async () => {
  vi.mocked(backend.call).mockImplementation(async (method) => method === "connection.list"
    ? { configs: [] } : method === "connection.listBuckets"
      ? { buckets: ["bucket", "bucket-two"] } : { connectionId: "s3-1", ok: true });
  vi.mocked(listAnalysisS3).mockResolvedValue({ objects: [], truncated: false });
  renderWithLanguage(<ConnectionDialog open onClose={close} onSaved={saved} />);
  pickType("s3");
  fireEvent.change(screen.getByPlaceholderText("My connection"), { target: { value: "Sales lake" } });
  fireEvent.click(screen.getByRole("button", { name: "Load buckets" }));
  fireEvent.click(await screen.findByRole("checkbox", { name: "bucket" }));
  fireEvent.click(screen.getByRole("checkbox", { name: "bucket-two" }));
  assert.equal(screen.queryByRole("combobox", { name: "Formato S3" }), null);
  fireEvent.change(screen.getByPlaceholderText("us-east-1 (optional)"), { target: { value: "us-east-1" } });
  fireEvent.change(screen.getByPlaceholderText("https://host:9000 (optional)"), { target: { value: "http://127.0.0.1:9000" } });
  fireEvent.change(screen.getByPlaceholderText("Access Key ID (optional)"), { target: { value: "omni_test" } });
  fireEvent.change(screen.getByPlaceholderText("Secret Access Key (optional)"), { target: { value: "omni_test_secret" } });
  fireEvent.click(screen.getByRole("button", { name: "Test connection" }));
  await waitFor(() => assert.equal(vi.mocked(listAnalysisS3).mock.calls.length, 1));
  fireEvent.click(screen.getByRole("button", { name: "Save connection" }));
  await waitFor(() => assert.equal(saved.mock.calls.length, 1));
  const add = vi.mocked(backend.call).mock.calls.find(([method]) => method === "connection.add");
  assert.ok(add);
  const params = add[1] as { config: { label: string; dialect: string; endpoint: string; user: string; options: unknown }; password: string };
  const config = params.config;
  assert.equal(config.label, "Sales lake");
  assert.equal(config.dialect, "s3");
  assert.equal(config.endpoint, "s3://bucket");
  assert.equal(config.user, "omni_test");
  assert.equal(params.password, "omni_test_secret");
  assert.deepEqual(config.options, { region: "us-east-1", endpoint: "http://127.0.0.1:9000", buckets: '["s3://bucket","s3://bucket-two"]', ducklakeMappings: "[]" });
});

test("restores and saves the DuckLake PostgreSQL metadata schema", async () => {
  vi.mocked(backend.call).mockImplementation(async (method) => method === "connection.list"
    ? { configs: [{ id: "pg-lake", label: "Lake catalog", dialect: "postgres", endpoint: "db:5432/lake", user: "reader" }] }
    : { connectionId: "s3-lake" });
  renderWithLanguage(<ConnectionDialog open editing={{ id: "s3-lake", label: "Lake", dialect: "s3", endpoint: "s3://bucket", user: "", options: {
    buckets: '["s3://bucket"]', ducklakeMappings: JSON.stringify([
      { prefix: "s3://bucket/gold", kind: "postgres", connectionId: "pg-lake", metadataSchema: "lake_meta" },
      { prefix: "s3://bucket/silver", kind: "postgres", connectionId: "pg-lake" },
      { prefix: "s3://bucket/raw", kind: "sqlite", path: "C:/lake/catalog.sqlite" },
    ]) } }} onClose={close} onSaved={saved} />);
  const schemas = screen.getAllByRole("textbox", { name: "Metadata schema (optional)" });
  assert.deepEqual(schemas.map((input) => (input as HTMLInputElement).value), ["lake_meta", ""]);
  assert.equal((await screen.findAllByRole("option", { name: "Lake catalog" })).length, 2);
  fireEvent.change(schemas[0]!, { target: { value: "  " } });
  fireEvent.change(schemas[1]!, { target: { value: " silver_meta " } });
  fireEvent.click(screen.getByRole("button", { name: "Save connection" }));
  await waitFor(() => assert.equal(saved.mock.calls.length, 1));
  const add = vi.mocked(backend.call).mock.calls.find(([method]) => method === "connection.add");
  assert.deepEqual(JSON.parse(String((add![1] as { config: ConnectionConfig }).config.options?.ducklakeMappings)), [
    { prefix: "s3://bucket/gold", kind: "postgres", connectionId: "pg-lake" },
    { prefix: "s3://bucket/silver", kind: "postgres", connectionId: "pg-lake", metadataSchema: "silver_meta" },
    { prefix: "s3://bucket/raw", kind: "sqlite", path: "C:/lake/catalog.sqlite" },
  ]);
});

test("loads S3 buckets and saves the selected ones", async () => {
  vi.mocked(backend.call).mockImplementation(async (method) => {
    if (method === "connection.list") return { configs: [] };
    if (method === "connection.listBuckets") return { buckets: ["bucket-a", "bucket-b"] };
    return { connectionId: "s3-1", ok: true };
  });
  renderWithLanguage(<ConnectionDialog open onClose={close} onSaved={saved} />);
  pickType("s3");
  fireEvent.change(screen.getByPlaceholderText("My connection"), { target: { value: "S3 account" } });
  fireEvent.click(screen.getByRole("button", { name: "Load buckets" }));
  const first = await screen.findByRole("checkbox", { name: "bucket-a" });
  assert.equal((first as HTMLInputElement).checked, false);
  fireEvent.click(first);
  assert.equal((first as HTMLInputElement).checked, true);
  fireEvent.click(screen.getByRole("button", { name: "Save connection" }));
  await waitFor(() => assert.equal(saved.mock.calls.length, 1));
  const add = vi.mocked(backend.call).mock.calls.find(([method]) => method === "connection.add");
  assert.ok(add);
  const { config } = add[1] as { config: { endpoint: string; options: { buckets: string } } };
  assert.equal(config.endpoint, "s3://bucket-a");
  assert.equal(config.options.buckets, '["s3://bucket-a"]');
});

test("saves an S3 account without buckets", async () => {
  vi.mocked(backend.call).mockImplementation(async (method) => method === "connection.list"
    ? { configs: [] } : { connectionId: "s3-empty", ok: true });
  renderWithLanguage(<ConnectionDialog open onClose={close} onSaved={saved} />);
  pickType("s3");
  fireEvent.change(screen.getByPlaceholderText("My connection"), { target: { value: "S3 account" } });
  fireEvent.click(screen.getByRole("button", { name: "Save connection" }));
  await waitFor(() => assert.equal(saved.mock.calls.length, 1));
  const add = vi.mocked(backend.call).mock.calls.find(([method]) => method === "connection.add");
  assert.ok(add);
  const { config } = add[1] as { config: { endpoint: string; options: { buckets: string } } };
  assert.equal(config.endpoint, "s3://");
  assert.equal(config.options.buckets, "[]");
});

test("keeps S3 fields focused after loading buckets, saving, and reopening", async () => {
  let stored: ConnectionConfig = { id: "s3-1", label: "S3", dialect: "s3", endpoint: "s3://bucket-a", user: "key", options: { buckets: '["s3://bucket-a"]' } };
  vi.mocked(backend.call).mockImplementation(async (method, params) => {
    if (method === "connection.list") return { configs: [] };
    if (method === "connection.listBuckets") return { buckets: ["bucket-a", "bucket-b"] };
    if (method === "connection.add") {
      stored = (params as { config: ConnectionConfig }).config;
      return { connectionId: "s3-1" };
    }
    return undefined;
  });
  function Harness() {
    const [open, setOpen] = useState(true);
    return <>
      <button onClick={() => setOpen(true)}>Reopen</button>
      {open && <ConnectionDialog open editing={stored} onClose={() => setOpen(false)} onSaved={() => setOpen(false)} />}
    </>;
  }
  renderWithLanguage(<Harness />);
  fireEvent.click(screen.getByRole("button", { name: "Load buckets" }));
  fireEvent.click(await screen.findByRole("checkbox", { name: "bucket-b" }));
  fireEvent.click(screen.getByRole("button", { name: "Save connection" }));
  await waitFor(() => assert.equal(screen.queryByRole("dialog"), null));
  fireEvent.click(screen.getByText("Reopen"));
  const region = screen.getByRole("textbox", { name: "Region" });
  region.focus();
  fireEvent.change(region, { target: { value: "us-east-1" } });
  assert.equal(document.activeElement, region);
  assert.equal((screen.getByRole("checkbox", { name: "bucket-b" }) as HTMLInputElement).checked, true);
});

test("does not expose an existing connection internal ID", () => {
  renderWithLanguage(
    <ConnectionDialog
      open
      editing={{ id: "conn-saved", label: "Saved", dialect: "postgres", endpoint: "db:5432/app", user: "user" }}
      onClose={close}
      onSaved={saved}
    />,
  );

  assert.equal(screen.queryByDisplayValue("conn-saved"), null);
  assert.equal(screen.queryByText("ID interno"), null);
  assert.ok(screen.getByRole("button", { name: "Save connection" }));
});

test("keeps focus in a connection field while editing", () => {
  vi.mocked(backend.call).mockResolvedValue({ configs: [] });
  renderWithLanguage(
    <ConnectionDialog
      open
      editing={{ id: "conn-saved", label: "Saved", dialect: "postgres", endpoint: "db:5432/app", user: "user" }}
      onClose={close}
      onSaved={saved}
    />,
  );

  const name = screen.getByRole("textbox", { name: "Name" });
  assert.equal(name, screen.getByDisplayValue("Saved"));
  name.focus();
  fireEvent.change(name, { target: { value: "Saved updated" } });
  assert.equal(document.activeElement, name);
  assert.equal(screen.getByDisplayValue("Saved updated"), name);
});

test("shows saved schemas first and filters the loaded schema list", async () => {
  const call = vi.mocked(backend.call);
  call.mockImplementation(async (method) => method === "connection.listSchemas"
    ? { schemas: ["zeta", "archive", "public", "beta"] }
    : { ok: true });
  renderWithLanguage(
    <ConnectionDialog
      open
      editing={{ id: "conn-saved", label: "Saved", dialect: "postgres", endpoint: "db:5432/app", user: "user", schemas: ["zeta", "public"] }}
      onClose={close}
      onSaved={saved}
    />,
  );

  const schemaList = document.querySelector(".connection-schema-list")!;
  const schemaRows = () => [...schemaList.querySelectorAll(".connection-schema-row")].map((row) => row.textContent?.replace("Selected", "").trim());
  assert.deepEqual(schemaRows(), ["public", "zeta"]);
  assert.ok(screen.getByText("2 selected of 2"));

  fireEvent.click(screen.getByRole("button", { name: "Load schemas" }));
  await screen.findByText("2 selected of 4");
  assert.deepEqual(schemaRows(), ["public", "zeta", "archive", "beta"]);

  fireEvent.change(screen.getByRole("textbox", { name: "Search schemas…" }), { target: { value: "ar" } });
  assert.deepEqual(schemaRows(), ["archive"]);
  fireEvent.click(screen.getByRole("button", { name: "Select visible" }));
  assert.ok(screen.getByText("3 selected of 4"));
});

test("duplicates editable fields with a new ID and empty password", async () => {
  const call = vi.mocked(backend.call);
  call.mockResolvedValue({ ok: true });
  renderWithLanguage(
    <ConnectionDialog
      open
      editing={{ id: "conn-saved", label: "Saved", dialect: "postgres", endpoint: "db:5432/app", user: "user" }}
      duplicating
      onClose={close}
      onSaved={saved}
    />,
  );

  assert.ok(screen.getByRole("heading", { name: "Duplicate connection" }));
  fireEvent.click(screen.getByRole("button", { name: "Save connection" }));
  await waitFor(() => assert.ok(call.mock.calls.length > 0));
  const [, params] = call.mock.calls.at(-1)!;
  const duplicatedParams = params as { password?: string; config: { id: string } };
  assert.equal(duplicatedParams.password, "");
  assert.notEqual(duplicatedParams.config.id, "conn-saved");
  assert.match(duplicatedParams.config.id, /^conn-[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i);
});

test("does not show the internal ID for a new connection", () => {
  renderWithLanguage(<ConnectionDialog open onClose={close} onSaved={saved} />);

  assert.equal(screen.queryByText("ID interno"), null);
});

test("tests and saves a new connection", async () => {
  const call = vi.mocked(backend.call);
  call.mockImplementation(async (method) => method === "connection.add"
    ? { ok: true, connectionId: "conn-new" }
    : { ok: true, latencyMs: 12 });
  renderWithLanguage(<ConnectionDialog open onClose={close} onSaved={saved} />);

  const dialog = screen.getByRole("dialog");
  pickType("postgres");
  fireEvent.change(screen.getByPlaceholderText("My connection"), { target: { value: "Warehouse" } });
  fireEvent.change(screen.getByPlaceholderText("e.g. 127.0.0.1"), { target: { value: "db.example" } });
  fireEvent.change(within(dialog).getAllByPlaceholderText("e.g. postgres")[1]!, { target: { value: "reporter" } });
  fireEvent.change(screen.getByLabelText("Password"), { target: { value: "secret" } });

  fireEvent.click(screen.getByRole("button", { name: "Test connection" }));
  assert.match((await screen.findByRole("status")).textContent!, /Test succeeded in 12ms/);
  assert.equal(call.mock.calls.some(([method]) => method === "connection.add"), false);
  fireEvent.change(screen.getByPlaceholderText("e.g. 127.0.0.1"), { target: { value: "other.example" } });
  assert.equal(screen.queryByRole("status"), null);
  fireEvent.change(screen.getByPlaceholderText("e.g. 127.0.0.1"), { target: { value: "db.example" } });

  const testCall = call.mock.calls.find(([method]) => method === "connection.test");
  assert.ok(testCall);
  const testParams = testCall[1] as { config: { label: string; endpoint: string; user: string }; password: string };
  assert.equal(testParams.config.label, "Warehouse");
  assert.equal(testParams.config.endpoint, "db.example:5432/postgres");
  assert.equal(testParams.config.user, "reporter");
  assert.equal(testParams.password, "secret");

  fireEvent.click(screen.getByRole("button", { name: "Save connection" }));
  await waitFor(() => assert.equal(saved.mock.calls.length, 1));
  assert.deepEqual(saved.mock.calls[0], ["conn-new"]);
  assert.ok(call.mock.calls.some(([method]) => method === "connection.add"));
});

test("shows failed connection test and recovers on retry", async () => {
  const call = vi.mocked(backend.call);
  let attempts = 0;
  call.mockImplementation(async (method) => {
    if (method === "connection.list") return { configs: [] };
    if (method === "connection.test" && attempts++ === 0) throw new Error("database offline");
    return { ok: true, latencyMs: 7 };
  });
  renderWithLanguage(<ConnectionDialog open onClose={close} onSaved={saved} />);

  const dialog = screen.getByRole("dialog");
  pickType("postgres");
  fireEvent.change(screen.getByPlaceholderText("e.g. 127.0.0.1"), { target: { value: "db.example" } });
  fireEvent.change(within(dialog).getAllByPlaceholderText("e.g. postgres")[1]!, { target: { value: "reporter" } });
  fireEvent.click(screen.getByRole("button", { name: "Test connection" }));
  assert.equal((await screen.findByRole("alert")).textContent, "database offline");

  fireEvent.click(screen.getByRole("button", { name: "Test connection" }));
  assert.ok(await screen.findByText("Test succeeded in 7ms"));
  assert.equal(screen.queryByText("database offline"), null);
});

test("saves a MongoDB URI and permits local anonymous connections", async () => {
  vi.mocked(backend.call).mockImplementation(async (method) => method === "connection.list"
    ? { configs: [] } : { connectionId: "mongo-1", ok: true });
  renderWithLanguage(<ConnectionDialog open onClose={close} onSaved={saved} />);
  pickType("mongodb");
  fireEvent.change(screen.getByPlaceholderText("My connection"), { target: { value: "MongoDB" } });
  fireEvent.change(screen.getByPlaceholderText("mongodb://localhost:27017/test?authSource=admin"), { target: { value: "mongodb+srv://example.mongodb.net/test?authSource=admin" } });
  assert.equal(screen.queryByRole("textbox", { name: "Host" }), null);
  fireEvent.click(screen.getByRole("button", { name: "Save connection" }));
  await waitFor(() => assert.equal(saved.mock.calls.length, 1));
  const add = vi.mocked(backend.call).mock.calls.find(([method]) => method === "connection.add");
  assert.ok(add);
  const params = add[1] as { config: ConnectionConfig; password: string };
  assert.equal(params.config.dialect, "mongodb");
  assert.equal(params.config.endpoint, "mongodb+srv://example.mongodb.net/test?authSource=admin");
  assert.equal(params.config.user, "");
  assert.equal(params.password, "");
});

test("asks before an outside click or Escape discards typed connection details", async () => {
  renderWithLanguage(<ConnectionDialog open onClose={close} onSaved={saved} />);
  const backdrop = () => document.querySelector(".fui-DialogSurface__backdrop")!;
  const dismiss = (how: "escape" | "backdrop") => how === "escape"
    ? fireEvent.keyDown(document.querySelector(".omni-connection-dialog")!, { key: "Escape" })
    : fireEvent.click(backdrop());
  fireEvent.change(screen.getByPlaceholderText("My connection"), { target: { value: "Warehouse" } });
  for (const how of ["backdrop", "escape"] as const) {
    dismiss(how);
    await screen.findByRole("alertdialog", { name: "Discard unsaved changes?" });
    fireEvent.click(await screen.findByRole("button", { name: "Keep editing" }));
    await waitFor(() => assert.equal(screen.queryByRole("alertdialog"), null));
    assert.equal(close.mock.calls.length, 0);
    assert.equal((screen.getByPlaceholderText("My connection") as HTMLInputElement).value, "Warehouse");
  }
  dismiss("backdrop");
  fireEvent.click(await screen.findByRole("button", { name: "Discard" }));
  assert.equal(close.mock.calls.length, 1);
});

test("closes an untouched connection dialog without asking", () => {
  renderWithLanguage(<ConnectionDialog open onClose={close} onSaved={saved} />);
  fireEvent.keyDown(screen.getByRole("dialog", { name: "New connection" }), { key: "Escape" });
  assert.equal(close.mock.calls.length, 1);
  assert.equal(screen.queryByRole("alertdialog"), null);
});
