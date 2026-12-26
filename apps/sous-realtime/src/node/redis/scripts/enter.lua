-- Adds a client to the presence of a channel, or replaces what is known about it.
-- ARGV: channel, node, client, its user, 1 or 0 for whether others learn when it is gone, what others
-- see of it, and 1 if the client was here before an interruption.
local channel, node, client, user, announces, info, returns = unpack(ARGV)
if is_known(node) then
  if returns == '1' and announces == '1' and not is_elsewhere('p:' .. channel, node, client) then
    -- The node was given up in the meantime, and others have learned that the client is gone.
    send('c:' .. channel, 'j 0  ', info)
  end
  enter(channel, node, client, user, announces, info)
end
