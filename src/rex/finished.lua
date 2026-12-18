-- Query the whole session on one connection. Never select a window that
-- contains other panes, since closing one block wouldn't free a window.
local session = rex.args.sid
local blocks = rex.call("session.list_blocks", {session_id = session}).blocks or {}
local counts = {}
for _, block in ipairs(blocks) do
    local id = block.window_id
    if id then counts[id] = (counts[id] or 0) + 1 end
end

local function query(block, method)
    return rex.call("block.method", {
        session_id = session, block_id = block.block_id, method = method
    })
end

local function finished(block)
    local status = query(block, "program_status")
    for _, record in ipairs(status.records or {}) do
        if (not record.id or record.id == "maid-review") and record.app == "maid" and record.owner
            and (record.state == "done" or record.state == "error") then
            local child = query(block, "process").child
            if child and child.pid == record.owner.pid then
                return {pid = child.pid, finished = record.updated_at, failed = record.state == "error"}
            end
        end
    end
end

local runs = {}
for _, block in ipairs(blocks) do
    if counts[block.window_id] == 1 then
        -- A pane may disappear between listing it and reading its status.
        local ok, run = pcall(finished, block)
        if ok and run then runs[block.block_id] = run end
    end
end
return runs
