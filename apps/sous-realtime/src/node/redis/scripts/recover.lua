-- Returns the epoch and the offset of the channel, whether everything after a position is there, and
-- offsets and messages in turn.
-- KEYS: position, history. ARGV: new epoch, TTL of the history, those of the position before and after the
-- first message, and either nothing or offset and epoch of the position, the most messages and bytes.
local position, history = unpack(KEYS)
local new_epoch, history_ttl, first_ttl, ttl, since, since_epoch, max_count, max_bytes = unpack(ARGV)
local epoch, offset = position_of(position, history, new_epoch, first_ttl, ttl)
since = tonumber(since)
local has_epoch = since_epoch == '' or since_epoch == epoch
if not since or not has_epoch or since > offset or offset - since > tonumber(max_count) then
  return { epoch, offset, 0, {} }
end
if since == offset then
  return { epoch, offset, 1, {} }
end
local size = trim(history, offset, tonumber(history_ttl))
max_bytes = tonumber(max_bytes)
local missed, bytes = read(history, 'XRANGE', id(since + 1), '+', offset - since, max_bytes, size)
if #missed ~= 2 * (offset - since) or bytes > max_bytes then
  return { epoch, offset, 0, {} }
end
return { epoch, offset, 1, missed }
