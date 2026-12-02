import { redirect } from "next/navigation";

/** Database projects are listed next to the apps. */
export default function DatabasesIndex() {
  redirect("/apps#bases-de-datos");
}
