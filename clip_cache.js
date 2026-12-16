// The worker needs completion, not a copy of the recording. Signal EOF
// only after nginx has received the entire response for proxy_store.
function headers(r) {
  delete r.headersOut['Content-Length'];
}

function discard(r, data, flags) {
  if (flags.last) r.sendBuffer('', flags);
}

export default { headers, discard };
