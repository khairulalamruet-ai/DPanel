/** One software of the marketplace as `GET /api/v1/admin/marketplace` lists it. */
export interface AdminSoftware {
  slug: string;
  name: string;
  category: string;
  category_name: string;
  description: string;
  license: string;
  homepage: string;
  /** `container` (can be offered), `builtin` (the panel has it) or `unavailable`. */
  kind: "container" | "builtin" | "unavailable";
  version: string;
  provided_by: string;
  reason: string;
  memory_mb: number;
  /** Where its logo is served (`null`: show the initials). */
  logo_url?: string | null;
  /** `app_<slug>` when the administrator made it a feature of plans; then only plans whose
   * feature set includes the key offer it. */
  feature_key?: string | null;
  /** Customers may install it. */
  offered: boolean;
  /** How many customer installations it has. */
  installs?: number;
}
