import { describe, expect, it } from "vitest";
import { regionFromRdsHost } from "./regions";

describe("regionFromRdsHost", () => {
  it("extracts the region from an RDS instance endpoint", () => {
    expect(regionFromRdsHost("mydb.abc123.sa-east-1.rds.amazonaws.com")).toBe("sa-east-1");
  });

  it("extracts the region from an Aurora cluster endpoint", () => {
    expect(
      regionFromRdsHost("mycluster.cluster-ro-xyz.eu-west-2.rds.amazonaws.com"),
    ).toBe("eu-west-2");
  });

  it("returns null for non-RDS hosts", () => {
    expect(regionFromRdsHost("localhost")).toBeNull();
    expect(regionFromRdsHost("db.example.com")).toBeNull();
    expect(regionFromRdsHost("")).toBeNull();
  });
});
