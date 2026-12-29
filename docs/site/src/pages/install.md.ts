import instructions from '../lib/install-instructions';
import type { APIRoute } from 'astro';

// Also expose the root Pages asset in standalone docs deployments.
export const GET: APIRoute = async () => new Response(
  instructions,
  { headers: { 'Content-Type': 'text/markdown; charset=utf-8' } },
);
