settings
{
	priority = 1
	exclude.where = !process.is_explorer && process.name != 'macexplorer' && process.name != 'macexplorer.exe'
	showdelay = 120
	modify.remove.duplicate = 1
	tip.enabled = true
}

import 'imports/theme.nss'
import 'imports/images.nss'
import 'imports/modify.nss'
import 'imports/archive.nss'

menu(mode='multiple' title='更多工具' image=icon.more_options)
{
}
