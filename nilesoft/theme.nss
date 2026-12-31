theme
{
	name = "modern"
	view = view.compact
	dark = true

	background
	{
		color = #141822
		opacity = 46
		effect = 2
	}

	font
	{
		name = "Microsoft YaHei UI"
		size = 10
		weight = 4
	}

	item
	{
		opacity = 100
		radius = 2
		prefix = 0
		text
		{
			normal = #f8fafc
			normal.disabled = #94a3b8
			select = #ffffff
			select.disabled = #94a3b8
		}
		back
		{
			select = [#ffffff, 22]
			select.disabled = [#ffffff, 8]
		}
		padding { left = 12 top = 3 right = 12 bottom = 3 }
		margin { left = 5 top = 2 right = 5 bottom = 2 }
	}

	border
	{
		enabled = true
		size = 1
		color = #ffffff
		opacity = 42
		radius = 3
	}

	shadow
	{
		enabled = false
	}

	separator
	{
		color = [#ffffff, 22]
	}

	symbol
	{
		normal = #e2e8f0
		normal.disabled = #64748b
		select = #ffffff
	}

	image
	{
		enabled = true
		color = [#f8fafc, #38bdf8, #1e293b]
		align = 2
	}
}
