SELECT
  `kwords`.`companies`.`id` AS `content_company_id`,
  `kwords`.`companies`.`name` AS `table_26__name`
FROM
  `kwords`.`companies`
WHERE
  `positionCaseInsensitiveUTF8` (`kwords`.`companies`.`name`, 'Rewo') > 0
GROUP BY
  `kwords`.`companies`.`id`,
  `kwords`.`companies`.`name`
ORDER BY
  `kwords`.`companies`.`name` ASC,
  `kwords`.`companies`.`id` ASC
LIMIT
  1000
