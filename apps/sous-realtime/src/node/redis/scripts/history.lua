-- Returns the epoch and the offset of the channel, and offsets and messages in turn. The epoch comes
-- alone when it is not the expected one.
-- KEYS: position, history. ARGV: new epoch, TTL of the history, those of the position before and after the
-- first message, the most messages or a negative number, the most bytes, 1 for the newest first, and
-- nothing or offset and epoch of the position after which, or in that order before which, it begins.
local position, history = unpack(KEYS)
local new_epoch, history_ttl, first_ttl, ttl, max_count, max_bytes, order, since, since_epoch = unpack(ARGV)
local epoch, offset = position_of(position, history, new_epoch, first_ttl, ttl)
since = tonumber(since)
if since and since_epoch ~= '' and since_epoch ~= epoch then
  return { epoch }
end
local size = trim(history, offset, tonumber(history_ttl))
-- Clients can ask for any position.
since = since and math.min(since, offset + 1)
local command, from, to = 'XRANGE', '-', '+'
if order == '1' then
  command, from, to = 'XREVRANGE', since and id(since - 1) or '+', '-'
elseif since then
  from = id(since + 1)
end
max_count, max_bytes = tonumber(max_count), tonumber(max_bytes)
return { epoch, offset, (read(history, command, from, to, max_count, max_bytes, size)) }
