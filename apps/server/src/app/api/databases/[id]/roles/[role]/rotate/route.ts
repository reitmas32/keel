import { getContext } from "@/lib/context";
import { databaseHandlers } from "@/lib/database-api";
import { withRequestLog } from "@/lib/request-log";

export const dynamic = "force-dynamic";

async function handlePOST(request: Request, { params }: { params: Promise<{ id: string; role: string }> }) {
  const { id, role } = await params;
  return databaseHandlers.rotateRole(await getContext(), request, id, role);
}

export const POST = withRequestLog(handlePOST);
