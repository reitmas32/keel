import { getContext } from "@/lib/context";
import { databaseHandlers } from "@/lib/database-api";
import { withRequestLog } from "@/lib/request-log";

export const dynamic = "force-dynamic";

async function handleGET(request: Request) {
  return databaseHandlers.list(await getContext(), request);
}

async function handlePOST(request: Request) {
  return databaseHandlers.link(await getContext(), request);
}

export const GET = withRequestLog(handleGET);
export const POST = withRequestLog(handlePOST);
