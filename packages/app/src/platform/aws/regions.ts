export const AWS_REGIONS = [
  "us-east-1",
  "us-east-2",
  "us-west-1",
  "us-west-2",
  "af-south-1",
  "ap-east-1",
  "ap-south-1",
  "ap-south-2",
  "ap-southeast-1",
  "ap-southeast-2",
  "ap-southeast-3",
  "ap-southeast-4",
  "ap-northeast-1",
  "ap-northeast-2",
  "ap-northeast-3",
  "ca-central-1",
  "ca-west-1",
  "eu-central-1",
  "eu-central-2",
  "eu-west-1",
  "eu-west-2",
  "eu-west-3",
  "eu-north-1",
  "eu-south-1",
  "eu-south-2",
  "il-central-1",
  "me-central-1",
  "me-south-1",
  "sa-east-1",
] as const;

export type AwsRegion = (typeof AWS_REGIONS)[number];

const RDS_HOST_RE = /\.([a-z]{2}(?:-[a-z]+)+-\d+)\.rds\.amazonaws\.com(?:\.cn)?$/i;

/**
 * Extract the AWS region from an RDS / Aurora endpoint hostname
 * (`<name>.<id>.<region>.rds.amazonaws.com`). Returns `null` for anything
 * else (localhost, CNAMEs, IPs, unknown regions).
 */
export function regionFromRdsHost(host: string): string | null {
  const m = RDS_HOST_RE.exec(host.trim());
  if (!m || !m[1]) return null;
  const region = m[1].toLowerCase();
  return (AWS_REGIONS as readonly string[]).includes(region) ? region : null;
}
