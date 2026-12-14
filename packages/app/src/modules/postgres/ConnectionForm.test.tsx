import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import type { ConnectionInput } from "@/platform/connection-registry/types";

const createMock = vi.fn(async (input: ConnectionInput) => ({
  id: "new-id",
  name: input.name,
  kind: input.kind,
  params: input.params,
}));
const updateMock = vi.fn();
const testConnectionMock = vi.fn();
const connectMock = vi.fn();
const invokeMock = vi.fn();

vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

vi.mock("@/platform/connection-registry/useConnections", () => ({
  useConnections: () => ({
    items: [],
    create: createMock,
    update: updateMock,
    refresh: vi.fn(),
  }),
}));

vi.mock("@/modules/context/components/ContextFolderRow", () => ({
  ContextFolderRow: () => null,
}));

vi.mock("./api", () => ({
  postgresApi: {
    testConnection: (...args: unknown[]) => testConnectionMock(...args),
    connect: (...args: unknown[]) => connectMock(...args),
    parseUrl: vi.fn(),
  },
}));

import { ConnectionForm } from "./ConnectionForm";

const RDS_HOST = "mydb.abc.sa-east-1.rds.amazonaws.com";

function fieldOf(label: string): HTMLElement {
  const el = Array.from(document.querySelectorAll("label")).find((l) =>
    (l.textContent ?? "").trim().startsWith(label),
  );
  const field = el?.parentElement;
  if (!field) throw new Error(`no field for label ${label}`);
  return field;
}

function input(label: string): HTMLInputElement {
  const el = fieldOf(label).querySelector("input");
  if (!el) throw new Error(`no input for label ${label}`);
  return el;
}

function select(label: string): HTMLSelectElement {
  const el = fieldOf(label).querySelector("select");
  if (!el) throw new Error(`no select for label ${label}`);
  return el;
}

function type(el: HTMLElement, value: string) {
  fireEvent.change(el, { target: { value } });
}

function renderForm() {
  return render(<ConnectionForm open onOpenChange={() => {}} mode="create" />);
}

function fillBasics(host = RDS_HOST) {
  type(input("Name"), "prod");
  type(input("Host"), host);
  type(input("Database"), "app");
  type(input("Username"), "ops_ana");
}

function chooseIam() {
  fireEvent.click(screen.getByRole("radio", { name: "AWS IAM" }));
}

beforeEach(() => {
  invokeMock.mockImplementation(async (cmd: string) => {
    if (cmd === "dynamo_list_aws_profiles") {
      return [{ name: "work", sso: true, region: "us-east-1" }];
    }
    return null;
  });
});

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

describe("Postgres ConnectionForm — AWS IAM", () => {
  it("hides the password and restricts SSL modes to verify-full default", () => {
    renderForm();
    expect(screen.getByLabelText("Password")).toBeInTheDocument();
    chooseIam();
    expect(screen.queryByLabelText("Password")).not.toBeInTheDocument();
    const ssl = select("SSL mode");
    expect(ssl.value).toBe("verify-full");
    expect(ssl.disabled).toBe(false);
    expect(Array.from(ssl.options).map((o) => o.value)).toEqual([
      "require",
      "verify-ca",
      "verify-full",
    ]);
  });

  it("restores the previous SSL mode when switching back to password", () => {
    renderForm();
    type(select("SSL mode"), "require");
    chooseIam();
    fireEvent.click(screen.getByRole("radio", { name: "Password" }));
    expect(select("SSL mode").value).toBe("require");
  });

  it("fills the region from an RDS host", () => {
    renderForm();
    chooseIam();
    type(input("Host"), RDS_HOST);
    expect(select("Region").value).toBe("sa-east-1");
  });

  it("fills the region from the signing host when set", () => {
    renderForm();
    chooseIam();
    fireEvent.click(screen.getByRole("button", { name: /Advanced/ }));
    type(input("Signing host"), "x.y.eu-west-2.rds.amazonaws.com");
    expect(select("Region").value).toBe("eu-west-2");
  });

  it("warns when the host is not an RDS endpoint", () => {
    renderForm();
    chooseIam();
    type(input("Host"), "localhost");
    expect(screen.getByRole("note")).toHaveTextContent(/Signing host/);
  });

  it("saves IAM + profile without a secret", async () => {
    renderForm();
    chooseIam();
    fillBasics();
    await waitFor(() => expect(screen.getByRole("option", { name: /work/ })).toBeInTheDocument());
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(createMock).toHaveBeenCalledTimes(1));
    const arg = createMock.mock.calls[0]![0];
    expect(arg.secret).toBeUndefined();
    expect(arg.params).toMatchObject({
      sslmode: "verify-full",
      auth: { method: "aws_iam", aws_auth: "profile", profile: "work", region: "sa-east-1" },
    });
    expect(arg.params).not.toHaveProperty("ssl_root_cert");
  });

  it("saves IAM + access keys with the JSON secret", async () => {
    renderForm();
    chooseIam();
    fillBasics();
    fireEvent.click(screen.getByRole("radio", { name: "Access Keys" }));
    type(input("Access Key ID"), "AKIA123");
    type(input("Secret Access Key"), "shh");
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(createMock).toHaveBeenCalledTimes(1));
    const arg = createMock.mock.calls[0]![0];
    expect(JSON.parse(arg.secret as string)).toEqual({
      access_key_id: "AKIA123",
      secret_access_key: "shh",
    });
    expect(arg.params).toMatchObject({
      auth: { method: "aws_iam", aws_auth: "access_keys", region: "sa-east-1" },
    });
    expect((arg.params as { auth: Record<string, unknown> }).auth).not.toHaveProperty("profile");
  });

  it("sends signing host/port and the CA path when set", async () => {
    renderForm();
    chooseIam();
    fillBasics("localhost");
    fireEvent.click(screen.getByRole("button", { name: /Advanced/ }));
    type(input("Signing host"), RDS_HOST);
    type(input("Signing port"), "5432");
    type(input("CA certificate"), "  /tmp/ca.pem ");
    type(select("SSL mode"), "verify-ca");
    await waitFor(() => expect(screen.getByRole("option", { name: /work/ })).toBeInTheDocument());
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(createMock).toHaveBeenCalledTimes(1));
    expect(createMock.mock.calls[0]![0].params).toMatchObject({
      sslmode: "verify-ca",
      ssl_root_cert: "/tmp/ca.pem",
      auth: {
        method: "aws_iam",
        signing_host: RDS_HOST,
        signing_port: 5432,
        region: "sa-east-1",
      },
    });
  });

  it("keeps the password-mode payload unchanged", async () => {
    renderForm();
    fillBasics("db.local");
    type(screen.getByLabelText("Password"), "pw");
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(createMock).toHaveBeenCalledTimes(1));
    expect(createMock.mock.calls[0]![0]).toEqual({
      name: "prod",
      kind: "postgres",
      params: {
        host: "db.local",
        port: 5432,
        database: "app",
        username: "ops_ana",
        sslmode: "prefer",
        application_name: null,
        read_only: false,
        auth: { method: "password" },
      },
      secret: "pw",
      color: null,
    });
  });
});

describe("Postgres ConnectionForm — AWS SSM tunnel", () => {
  function chooseTunnel() {
    fireEvent.click(screen.getByRole("radio", { name: "AWS SSM" }));
  }

  it("sends a tunnel by instance id inheriting the IAM profile and region", async () => {
    renderForm();
    chooseIam();
    fillBasics();
    chooseTunnel();
    type(screen.getByLabelText("Tunnel target"), "i-0123456789abcdef0");
    await waitFor(() =>
      expect(screen.getAllByRole("option", { name: /work/ }).length).toBeGreaterThan(0),
    );
    expect(select("Tunnel profile").value).toBe("");
    expect(select("Tunnel profile").options[0]!.textContent).toBe("Same as IAM authentication");
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(createMock).toHaveBeenCalledTimes(1));
    const params = createMock.mock.calls[0]![0].params as Record<string, unknown>;
    expect(params.tunnel).toEqual({ kind: "aws_ssm", target: "i-0123456789abcdef0" });
    expect(params.host).toBe(RDS_HOST);
    expect(params.sslmode).toBe("verify-full");
  });

  it("sends a parameter target with explicit profile, region and remote endpoint", async () => {
    renderForm();
    fillBasics("db.internal.example");
    type(screen.getByLabelText("Password"), "pw");
    chooseTunnel();
    fireEvent.click(screen.getByRole("radio", { name: "SSM parameter" }));
    type(screen.getByLabelText("Tunnel target"), " /network/bastion-instance-id ");
    await waitFor(() =>
      expect(screen.getAllByRole("option", { name: /work/ }).length).toBeGreaterThan(0),
    );
    type(select("Tunnel profile"), "work");
    type(select("Tunnel region"), "us-east-1");
    fireEvent.click(screen.getByRole("button", { name: /Remote endpoint/ }));
    type(input("Remote host"), "10.0.0.12");
    type(input("Remote port"), "6432");
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(createMock).toHaveBeenCalledTimes(1));
    const arg = createMock.mock.calls[0]![0];
    expect(arg.secret).toBe("pw");
    expect((arg.params as Record<string, unknown>).tunnel).toEqual({
      kind: "aws_ssm",
      target: "ssm:/network/bastion-instance-id",
      remote_host: "10.0.0.12",
      remote_port: 6432,
      profile: "work",
      region: "us-east-1",
    });
  });

  it("blocks save with password auth until a tunnel profile and region are chosen", async () => {
    renderForm();
    fillBasics("db.internal.example");
    chooseTunnel();
    type(screen.getByLabelText("Tunnel target"), "i-0123456789abcdef0");
    expect(select("Tunnel profile").options[0]!.textContent).toBe("Select a profile…");
    expect(screen.getByText("Select a profile")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Save" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Test" })).toBeDisabled();
  });

  it("rejects a malformed instance id", () => {
    renderForm();
    chooseIam();
    fillBasics();
    chooseTunnel();
    type(screen.getByLabelText("Tunnel target"), "bastion");
    expect(screen.getByText(/Expected an instance id/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Save" })).toBeDisabled();
  });

  it("does not warn about the signing host when tunneled", () => {
    renderForm();
    chooseIam();
    type(input("Host"), "db.internal.example");
    expect(screen.getByRole("note")).toBeInTheDocument();
    chooseTunnel();
    expect(screen.queryByRole("note")).not.toBeInTheDocument();
  });

  it("loads an existing tunnel in edit mode", () => {
    render(
      <ConnectionForm
        open
        onOpenChange={() => {}}
        mode="edit"
        initial={
          {
            id: "c1",
            name: "prod",
            kind: "postgres",
            params: {
              host: RDS_HOST,
              port: 5432,
              database: "app",
              username: "ops_ana",
              sslmode: "verify-full",
              read_only: true,
              auth: {
                method: "aws_iam",
                aws_auth: "profile",
                profile: "work",
                region: "sa-east-1",
              },
              tunnel: { kind: "aws_ssm", target: "ssm:/network/bastion", remote_port: 6432 },
            },
          } as never
        }
      />,
    );
    expect(screen.getByRole("radio", { name: "AWS SSM" })).toHaveAttribute("aria-checked", "true");
    expect(screen.getByRole("radio", { name: "SSM parameter" })).toHaveAttribute(
      "aria-checked",
      "true",
    );
    expect(screen.getByLabelText<HTMLInputElement>("Tunnel target").value).toBe("/network/bastion");
    expect(input("Remote port").value).toBe("6432");
  });

  it("leaves the tunnel out of the payload when None", async () => {
    renderForm();
    fillBasics("db.local");
    chooseTunnel();
    fireEvent.click(screen.getByRole("radio", { name: "None" }));
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(createMock).toHaveBeenCalledTimes(1));
    expect(createMock.mock.calls[0]![0].params).not.toHaveProperty("tunnel");
  });
});

describe("Postgres ConnectionForm — Save & Connect", () => {
  it("creates a single connection when clicked twice while connecting", async () => {
    let finishConnect: () => void = () => {};
    connectMock.mockImplementation(
      () => new Promise<void>((resolve) => (finishConnect = resolve)),
    );
    renderForm();
    fillBasics();
    type(input("Password"), "pw");
    const button = screen.getByRole("button", { name: "Save & Connect" });
    fireEvent.click(button);
    fireEvent.click(button);
    await waitFor(() => expect(connectMock).toHaveBeenCalledTimes(1));
    expect(button).toBeDisabled();
    fireEvent.click(button);
    finishConnect();
    await waitFor(() => expect(button).not.toBeDisabled());
    expect(createMock).toHaveBeenCalledTimes(1);
    expect(connectMock).toHaveBeenCalledWith("new-id");
  });
});
