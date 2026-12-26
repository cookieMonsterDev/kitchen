-- Says whether a node has subscribers for a channel. ARGV: channel, node, and if it has some, how many
-- milliseconds the channel can be empty before the backend learns about it.
if is_known(ARGV[2]) then
  set_occupied(unpack(ARGV))
end
