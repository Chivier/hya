const pages = 'https://chrono-foundry.github.io/hya';
const site = 'https://hyagent.ai';

export default {
  async fetch(request) {
    const url = new URL(request.url);
    if (!['GET', 'HEAD'].includes(request.method)) {
      return new Response(null, { status: 405, headers: { Allow: 'GET, HEAD' } });
    }
    if (url.origin !== site) {
      return Response.redirect(site + url.pathname + url.search, 301);
    }

    // Fetch only public files, never forwarding browser cookies or credentials.
    const upstream = pages + url.pathname + url.search;
    const response = await fetch(upstream, { method: request.method, redirect: 'manual' });
    const location = response.headers.get('Location');
    if (location && response.status >= 300 && response.status < 400) {
      const target = new URL(location, upstream);
      // Directory redirects must stay on the public domain. A Pages custom
      // domain pointing back here would loop, so reject unexpected redirects.
      if (!target.href.startsWith(pages + '/')) return new Response(null, { status: 502 });
      return Response.redirect(site + target.href.slice(pages.length), response.status);
    }
    return response;
  },
};
