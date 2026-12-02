import { getContext } from "@/lib/context";
import { databaseHandlers } from "@/lib/database-api";
import { withRequestLog } from "@/lib/request-log";

export const dynamic = "force-dynamic";

async function handleGET(request: Request, { params }: { params: Promise<{ id: string }> }) {
  return databaseHandlers.schemas(await getContext(), request, (await params).id);
}

export const GET = withRequestLog(handleGET);
